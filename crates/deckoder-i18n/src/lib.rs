//! Interface strings, on the model of LittleBigMouse, Omniphony Studio and
//! Meteroscope: one JSON catalogue per language (key → text), embedded at
//! build time, English as the fallback for a missing entry.
//!
//! ```ignore
//! ui.button(tr!("menu.save"));                     // text of this frame
//! self.info(msg!("status.key_copied", pos = p));   // kept, shown later
//! ```
//!
//! `tr!` translates now; `msg!` keeps the key and its arguments in a
//! [`Message`], translated each time it is shown, for a text that outlives the
//! frame (the status bar) and must follow a change of language.
//!
//! The language is process-wide (one interface per process) and changes on the
//! fly: egui redraws every frame. Tests check that every catalogue has the
//! keys and `{placeholders}` of English, so the fallback never hides a gap.
//!
//! Adding a language: `locales/<tag>.json` with every key of `en.json`, one
//! entry in [`LANGUAGES`] and, at the same index, its `include_str!` in
//! `SOURCES`.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt::Display;
use std::path::PathBuf;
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
/// `LANGUAGE` (GNU's list of preferences, `fr:en`), then `LC_ALL`,
/// `LC_MESSAGES` and `LANG`. Then the desktop's choice, which a session may
/// not export: KDE's `plasma-localerc` (language, then region). The system's
/// preferred languages last.
pub fn system_language() -> Language {
    let env = |key| std::env::var(key).ok();
    let preferences = env("LANGUAGE")
        .into_iter()
        .flat_map(|list| split_list(&list));
    let variables = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(env);
    let desktop = desktop_languages(&kde_files());
    first_supported(
        preferences
            .chain(variables)
            .chain(desktop)
            .chain(sys_locale::get_locales()),
    )
}

/// `$XDG_CONFIG_HOME`, else `$HOME/.config`. A relative or empty value is
/// ignored: it would name a different folder for each working directory.
pub fn config_home() -> Option<PathBuf> {
    config_home_from(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

fn config_home_from(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let absolute = |v: OsString| Some(PathBuf::from(v)).filter(|p| p.is_absolute());
    xdg.and_then(absolute)
        .or_else(|| home.and_then(absolute).map(|h| h.join(".config")))
}

fn split_list(list: &str) -> Vec<String> {
    list.split(':').map(str::to_owned).collect()
}

/// KDE's `plasma-localerc` files, most specific first: the user's, then the
/// system's (`$XDG_CONFIG_DIRS`, `/etc/xdg` by default).
fn kde_files() -> Vec<PathBuf> {
    let system = std::env::var_os("XDG_CONFIG_DIRS")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/etc/xdg".into());
    config_home()
        .into_iter()
        .chain(std::env::split_paths(&system).filter(|p| p.is_absolute()))
        .map(|dir| dir.join("plasma-localerc"))
        .collect()
}

/// The languages KDE's settings choose, in order of preference: the
/// translations (`[Translations] LANGUAGE=fr:en_US`), then the region
/// (`[Formats] LANG=fr_FR.UTF-8`), as KDE itself reads them from `files`
/// (see [`kde_values`]); none if no file says, or if the value is empty.
fn desktop_languages(files: &[PathBuf]) -> Vec<String> {
    let values = kde_values(files);
    let get = |group: &str, key: &str| {
        values
            .get(&(group.to_owned(), key.to_owned()))
            .cloned()
            .flatten()
            .filter(|v| !v.is_empty())
    };
    let mut out = get("Translations", "LANGUAGE")
        .map(|v| split_list(&v))
        .unwrap_or_default();
    out.extend(get("Formats", "LANG"));
    out
}

/// The effective entries of KDE settings `files`, most specific first, keyed
/// by (group, key); `None` for a deleted entry. KConfig's rules: the least
/// specific file is read first and each more specific one overrides it, but
/// `[$i]` locks (alone before any group: the whole file; after a group's
/// name: that group; after a key: that entry). A locked entry keeps its first
/// value, in its own file as in the files above; a group locked anywhere in a
/// file is closed to the files above. Unlocked, the last entry of a file
/// wins. `Key[$d]` deletes and an empty value is a value: both mask the files
/// below. `Key[fr]=` is the value for one locale, not the key's own, and is
/// skipped. Checked against `kreadconfig6` on the cases of the tests.
fn kde_values(files: &[PathBuf]) -> HashMap<(String, String), Option<String>> {
    let mut values = HashMap::new();
    let mut locked_keys = std::collections::HashSet::new();
    let mut locked_groups = std::collections::HashSet::new();
    for file in files.iter().rev() {
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        // Groups this file locks: closed to the files above only, its own
        // later lines in them still count (each key once).
        let mut new_groups = Vec::new();
        let mut group = String::new();
        let mut group_locked = false;
        let mut in_group = false;
        let mut file_locked = false;
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                let parts = brackets(line);
                if !in_group && parts == ["$i"] {
                    file_locked = true;
                    continue;
                }
                in_group = true;
                group = parts
                    .iter()
                    .filter(|p| !p.starts_with('$'))
                    .copied()
                    .collect::<Vec<_>>()
                    .join("][");
                group_locked = parts.iter().any(|p| p.starts_with('$') && p.contains('i'));
                if group_locked {
                    new_groups.push(group.clone());
                }
                continue;
            }
            // `Key[$d]` deletes and has no `=`.
            let (key, value) = line.split_once('=').unwrap_or((line, ""));
            let name = key.split('[').next().unwrap_or("").trim();
            let options = brackets(&key[name.len()..]);
            if options.iter().any(|o| !o.starts_with('$')) {
                continue;
            }
            let flags: String = options.concat();
            if !line.contains('=') && !flags.contains('d') {
                continue;
            }
            let id = (group.clone(), name.to_owned());
            if locked_groups.contains(&group) || locked_keys.contains(&id) {
                continue;
            }
            let value = (!flags.contains('d')).then(|| value.trim().to_owned());
            values.insert(id.clone(), value);
            if flags.contains('i') || group_locked || file_locked {
                locked_keys.insert(id);
            }
        }
        locked_groups.extend(new_groups);
        if file_locked {
            break;
        }
    }
    values
}

/// The contents of the `[…]` of `text`, in order: `[Formats][$i]` gives
/// `Formats` and `$i`.
fn brackets(text: &str) -> Vec<&str> {
    text.split('[')
        .skip(1)
        .filter_map(|part| part.split_once(']').map(|(inside, _)| inside.trim()))
        .collect()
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
    tr_at(CURRENT.load(Ordering::Relaxed), key)
}

/// [`tr`] in the language of index `lang` in [`LANGUAGES`].
fn tr_at(lang: usize, key: &'static str) -> &'static str {
    let cats = catalogs();
    cats[lang]
        .get(key)
        .or_else(|| cats[0].get(key))
        .copied()
        .unwrap_or(key)
}

/// Replaces the named parameters `{name}` of `template`.
pub fn fill(template: &str, args: &[(&str, &dyn Display)]) -> String {
    fill_with(template, |name| {
        args.iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.to_string())
    })
}

/// One pass over `template`: an inserted value is copied as it is, never read
/// again for parameters (a layer named `Keys {count}` stays so). A `{name}`
/// without a value, or a lone brace, is kept.
fn fill_with(template: &str, mut value: impl FnMut(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find(['{', '}']) {
            Some(end) if after.as_bytes()[end] == b'}' => {
                match value(&after[..end]) {
                    Some(v) => out.push_str(&v),
                    None => out.push_str(&rest[start..start + end + 2]),
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A text kept as a catalogue key and its arguments, translated each time it
/// is shown: a status message follows a change of language. Built by
/// [`msg!`], or from a plain string for a text that comes from elsewhere (an
/// error of the system or of the profile), shown as it is.
#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    Text(String),
    Key {
        key: &'static str,
        args: Vec<(&'static str, Message)>,
    },
    /// `items`, separated by `separator`.
    Join {
        items: Vec<Message>,
        separator: Box<Message>,
    },
}

impl Message {
    /// `items` separated by `separator`, both translated when shown.
    pub fn join(items: Vec<Message>, separator: Message) -> Self {
        Self::Join {
            items,
            separator: Box::new(separator),
        }
    }

    /// The text in the current language.
    pub fn text(&self) -> String {
        self.text_at(CURRENT.load(Ordering::Relaxed))
    }

    /// The text in the language of index `lang` in [`LANGUAGES`].
    fn text_at(&self, lang: usize) -> String {
        match self {
            Self::Text(t) => t.clone(),
            Self::Key { key, args } => fill_with(tr_at(lang, key), |name| {
                args.iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, m)| m.text_at(lang))
            }),
            Self::Join { items, separator } => items
                .iter()
                .map(|m| m.text_at(lang))
                .collect::<Vec<_>>()
                .join(&separator.text_at(lang)),
        }
    }
}

impl From<String> for Message {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<&str> for Message {
    fn from(text: &str) -> Self {
        Self::Text(text.to_owned())
    }
}

/// An argument of [`msg!`]: a [`Message`], translated with the text around
/// it, or anything displayable, kept as it reads.
pub trait ToArg {
    fn to_arg(&self) -> Message;
}

impl ToArg for Message {
    fn to_arg(&self) -> Message {
        self.clone()
    }
}

impl<T: Display + ?Sized> ToArg for T {
    fn to_arg(&self) -> Message {
        Message::Text(self.to_string())
    }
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

/// `msg!("key", n = 3)`: like [`tr!`], but a [`Message`] translated when
/// shown rather than now. An argument may itself be a `Message`.
#[macro_export]
macro_rules! msg {
    ($key:literal) => {
        $crate::Message::Key { key: $key, args: ::std::vec::Vec::new() }
    };
    ($key:literal, $($name:ident = $value:expr),+ $(,)?) => {{
        #[allow(unused_imports)]
        use $crate::ToArg as _;
        $crate::Message::Key {
            key: $key,
            args: ::std::vec![$((stringify!($name), (&$value).to_arg())),+],
        }
    }};
}

#[cfg(test)]
mod tests;
