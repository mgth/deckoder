//! A profile is a directory:
//!
//! ```text
//! deck.toml          settings, initial layer stack, exclusive groups, default style
//! layers/<name>.toml one file per layer; the file stem is the layer name
//! icons/…            any files the layers refer to
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Appearance, Layer};

pub const DECK_FILE: &str = "deck.toml";
pub const LAYERS_DIR: &str = "layers";
pub const SCRIPTS_DIR: &str = "scripts";
/// Extension of script files.
pub const SCRIPT_EXT: &str = "luau";

/// Contents of `deck.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeckSettings {
    /// Screen brightness, 0–100.
    pub brightness: u8,
    /// Layers visible at start-up, from bottom to top.
    pub stack: Vec<String>,
    /// Exclusive groups: showing one layer of a group hides the others.
    pub groups: BTreeMap<String, Vec<String>>,
    /// Default appearance of every key.
    pub style: Appearance,
    pub render: RenderOptions,
    /// Brightness while the session is locked; keys do nothing then.
    pub lock_brightness: u8,
    pub keyboard: KeyboardSettings,
    /// Program and arguments that open web pages, the URL added last:
    /// `["firefox", "-P", "default"]`. Empty: the desktop's default application.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub browser: Vec<String>,
}

/// Keyboard layout used to type texts and find keys; empty fields are read
/// from the desktop's settings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KeyboardSettings {
    pub layout: String,
    pub variant: String,
}

impl Default for DeckSettings {
    fn default() -> Self {
        Self {
            brightness: 80,
            stack: Vec::new(),
            groups: BTreeMap::new(),
            style: Appearance::default(),
            render: RenderOptions::default(),
            lock_brightness: 0,
            keyboard: KeyboardSettings::default(),
            browser: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RenderOptions {
    /// Radius of the key corners relative to the key size; 0 for square keys.
    pub corner_radius: f32,
    /// Icon theme used for icon names; empty for the desktop's default.
    pub icon_theme: String,
    /// Font families tried in order for labels.
    pub fonts: Vec<String>,
    /// Colour correction of the deck's screen: a 3D LUT (`.cube`), relative to
    /// the profile. Applied by the daemon only, not in the editor's preview.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub lut: String,
    /// Subpixel rendering matched to the deck's screen; daemon only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleartype: Option<ClearTypeOptions>,
}

/// Subpixel pattern of the screen, and how much to blur it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClearTypeOptions {
    /// Image of the pattern at 3× supersampling, relative to the profile; empty
    /// for the Stream Deck XL's.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub kernel: String,
    /// Gaussian blur of the pattern, in supersampled pixels, 0 to
    /// [`MAX_CLEARTYPE_BLUR`].
    #[serde(deserialize_with = "cleartype_blur")]
    pub blur: f32,
}

/// Largest ClearType blur: its kernel spans three times as many pixels.
pub const MAX_CLEARTYPE_BLUR: f32 = 4.0;

fn cleartype_blur<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
    let blur = f32::deserialize(d)?;
    if (0.0..=MAX_CLEARTYPE_BLUR).contains(&blur) {
        Ok(blur)
    } else {
        Err(serde::de::Error::custom(format!(
            "flou ClearType invalide : {blur} (attendu entre 0 et {MAX_CLEARTYPE_BLUR})"
        )))
    }
}

impl Default for ClearTypeOptions {
    fn default() -> Self {
        Self {
            kernel: String::new(),
            blur: 1.0,
        }
    }
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            corner_radius: 0.18,
            icon_theme: String::new(),
            fonts: vec![
                "Noto Sans".into(),
                "DejaVu Sans".into(),
                "sans-serif".into(),
            ],
            lut: String::new(),
            cleartype: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    /// Directory the profile was loaded from; relative icon paths start here.
    pub dir: PathBuf,
    pub settings: DeckSettings,
    pub layers: BTreeMap<String, Layer>,
}

/// One file of the profile that could not be read.
#[derive(Debug, Clone)]
pub struct FileError {
    pub path: PathBuf,
    pub message: String,
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} : {}", self.path.display(), self.message.trim_end())
    }
}

/// Every file of the profile that failed to load.
#[derive(Debug, Clone, thiserror::Error)]
pub struct LoadError(pub Vec<FileError>);

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, e) in self.0.iter().enumerate() {
            if i > 0 {
                writeln!(f)?;
            }
            write!(f, "{e}")?;
        }
        Ok(())
    }
}

impl Profile {
    /// Loads a profile directory. Fails, listing every broken file, if any file does
    /// not parse: a daemon reloading a half-edited profile keeps the previous one.
    pub fn load(dir: impl AsRef<Path>) -> Result<Profile, LoadError> {
        let dir = dir.as_ref().to_path_buf();
        let mut errors = Vec::new();

        let deck_path = dir.join(DECK_FILE);
        let settings = match std::fs::read_to_string(&deck_path) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e: toml::de::Error| {
                errors.push(FileError {
                    path: deck_path.clone(),
                    message: e.to_string(),
                });
                DeckSettings::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => DeckSettings::default(),
            Err(e) => {
                errors.push(FileError {
                    path: deck_path.clone(),
                    message: e.to_string(),
                });
                DeckSettings::default()
            }
        };

        let mut layers = BTreeMap::new();
        let layers_dir = dir.join(LAYERS_DIR);
        let mut paths: Vec<PathBuf> = match std::fs::read_dir(&layers_dir) {
            Ok(rd) => rd
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.extension()
                        .is_some_and(|x| x == "toml" || x == SCRIPT_EXT)
                })
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                errors.push(FileError {
                    path: layers_dir.clone(),
                    message: e.to_string(),
                });
                Vec::new()
            }
        };
        // Written layers first, so that a generator with the same name is the
        // one reported.
        paths.sort_by_key(|p| (p.extension().is_some_and(|x| x == SCRIPT_EXT), p.clone()));
        for path in paths {
            let Some(name) = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
                continue;
            };
            if path.extension().is_some_and(|x| x == SCRIPT_EXT) {
                if layers.contains_key(&name) {
                    errors.push(FileError {
                        path,
                        message: format!(
                            "le calque « {name} » est à la fois écrit ({name}.toml) et généré ({name}.{SCRIPT_EXT}) : garder un seul des deux"
                        ),
                    });
                } else {
                    layers.insert(
                        name.clone(),
                        Layer {
                            name,
                            generated: true,
                            ..Default::default()
                        },
                    );
                }
                continue;
            }
            let parsed = std::fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|t| toml::from_str::<Layer>(&t).map_err(|e| e.to_string()));
            match parsed {
                Ok(mut layer) => {
                    layer.name = name.clone();
                    layers.insert(name, layer);
                }
                Err(message) => errors.push(FileError { path, message }),
            }
        }

        if errors.is_empty() {
            Ok(Profile {
                dir,
                settings,
                layers,
            })
        } else {
            Err(LoadError(errors))
        }
    }

    /// Path of the script that generates the layer `name`.
    pub fn layer_script_path(&self, name: &str) -> PathBuf {
        self.dir
            .join(LAYERS_DIR)
            .join(format!("{name}.{SCRIPT_EXT}"))
    }

    /// Path of the script named `name`.
    pub fn script_path(&self, name: &str) -> PathBuf {
        self.dir
            .join(SCRIPTS_DIR)
            .join(format!("{name}.{SCRIPT_EXT}"))
    }

    /// Names of the scripts in `scripts/`, sorted.
    pub fn script_names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.dir.join(SCRIPTS_DIR))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                (p.extension()? == SCRIPT_EXT)
                    .then(|| p.file_stem()?.to_str().map(str::to_owned))?
            })
            .collect();
        names.sort();
        names
    }

    /// Problems that do not prevent using the profile: references to layers or
    /// scripts that do not exist.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut missing = Vec::new();
        let mut invalid = Vec::new();
        let mut check = |name: &str, context: String| {
            if !self.layers.contains_key(name) {
                out.push(format!("{context} : le calque « {name} » n'existe pas"));
            }
        };
        for name in &self.settings.stack {
            check(name, format!("{DECK_FILE}, stack"));
        }
        for (group, members) in &self.settings.groups {
            for name in members {
                check(name, format!("{DECK_FILE}, groupe « {group} »"));
            }
        }
        for layer in self.layers.values() {
            for (pos, button) in &layer.buttons {
                let context = format!("calque « {} », touche {pos}", layer.name);
                if let Some(action) = &button.action {
                    for name in action.layer_refs() {
                        check(name, context.clone());
                    }
                    for s in action.invalid_waits() {
                        invalid.push(format!("{context} : attente de {s} s invalide"));
                    }
                }
                if let Some(active) = &button.active {
                    check(&active.when, context.clone());
                }
                if let Some(script) = &button.script
                    && !self.script_path(script).is_file()
                {
                    missing.push(format!(
                        "{context} : le script {SCRIPTS_DIR}/{script}.{SCRIPT_EXT} n'existe pas"
                    ));
                }
            }
        }
        out.extend(missing);
        out.extend(invalid);
        out
    }

    /// The exclusive groups `layer` belongs to.
    pub fn groups_of<'a>(&'a self, layer: &'a str) -> impl Iterator<Item = &'a Vec<String>> + 'a {
        self.settings
            .groups
            .values()
            .filter(move |members| members.iter().any(|m| m == layer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(dir: &Path, rel: &str, text: &str) {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    #[test]
    fn loads_a_directory_and_reports_dangling_refs() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "deck.toml",
            "brightness = 50\nstack = [\"Main\", \"Ghost\"]\n",
        );
        write(
            tmp.path(),
            "layers/Main.toml",
            "[buttons.\"1,1\"]\naction = { type = \"layer\", op = \"show\", layer = \"Nope\" }\n",
        );
        let p = Profile::load(tmp.path()).unwrap();
        assert_eq!(p.settings.brightness, 50);
        assert_eq!(p.layers["Main"].name, "Main");
        let w = p.warnings();
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w.iter().any(|m| m.contains("Ghost")));
        assert!(w.iter().any(|m| m.contains("Nope") && m.contains("1,1")));
    }

    #[test]
    fn lists_every_broken_file() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "deck.toml", "brigthness = 50\n");
        write(tmp.path(), "layers/A.toml", "[buttons.\"0,1\"]\n");
        write(tmp.path(), "layers/B.toml", "fill = []\n");
        let err = Profile::load(tmp.path()).unwrap_err();
        assert_eq!(err.0.len(), 2, "{err}");
    }

    #[test]
    fn cleartype_blur_is_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        for bad in ["inf", "nan", "-1.0", "1e9"] {
            write(
                tmp.path(),
                "deck.toml",
                &format!("[render.cleartype]\nblur = {bad}\n"),
            );
            let err = Profile::load(tmp.path()).unwrap_err();
            assert!(err.to_string().contains("flou ClearType"), "{bad}: {err}");
        }
        write(tmp.path(), "deck.toml", "[render.cleartype]\nblur = 2.5\n");
        let p = Profile::load(tmp.path()).unwrap();
        assert_eq!(p.settings.render.cleartype.unwrap().blur, 2.5);
    }

    #[test]
    fn layer_scripts_are_generated_layers() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "deck.toml", "stack = [\"Pavé\"]\n");
        write(tmp.path(), "layers/Pavé.luau", "return {}\n");
        let p = Profile::load(tmp.path()).unwrap();
        assert!(p.layers["Pavé"].generated);
        assert!(p.warnings().is_empty(), "{:?}", p.warnings());
        write(tmp.path(), "layers/Pavé.toml", "fill = []\n");
        let err = Profile::load(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("à la fois écrit"), "{err}");
    }
}
