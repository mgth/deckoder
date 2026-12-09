//! The profile being edited: undo history, unsaved changes, saving.

use std::path::Path;
use std::time::{Duration, Instant};

use deckoder_model::{LoadError, Profile};

/// Edits of the same kind closer than this share one undo step (typing a label,
/// dragging a slider).
const COALESCE: Duration = Duration::from_millis(800);
const MAX_UNDO: usize = 200;

pub struct Document {
    pub profile: Profile,
    /// The profile as it is on disk.
    saved: Profile,
    undo: Vec<Profile>,
    redo: Vec<Profile>,
    last_edit: Option<(String, Instant)>,
}

impl Document {
    pub fn load(dir: &Path) -> Result<Self, LoadError> {
        let profile = Profile::load(dir)?;
        Ok(Self {
            saved: profile.clone(),
            profile,
            undo: Vec::new(),
            redo: Vec::new(),
            last_edit: None,
        })
    }

    /// A profile that is not on disk yet: everything is written at the first save.
    pub fn new(profile: Profile) -> Self {
        Self {
            saved: Profile {
                dir: profile.dir.clone(),
                settings: Default::default(),
                layers: Default::default(),
            },
            profile,
            undo: Vec::new(),
            redo: Vec::new(),
            last_edit: None,
        }
    }

    /// Applies an edit as one undo step. Consecutive edits with the same `key`
    /// within a short delay are merged into one step; an empty key never merges.
    pub fn edit(&mut self, key: &str, f: impl FnOnce(&mut Profile)) {
        let before = self.profile.clone();
        f(&mut self.profile);
        if self.profile == before {
            return;
        }
        let merge = !key.is_empty()
            && self
                .last_edit
                .as_ref()
                .is_some_and(|(k, t)| k == key && t.elapsed() < COALESCE);
        if !merge {
            self.undo.push(before);
            if self.undo.len() > MAX_UNDO {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
        self.last_edit = Some((key.to_owned(), Instant::now()));
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo(&mut self) {
        if let Some(p) = self.undo.pop() {
            self.redo.push(std::mem::replace(&mut self.profile, p));
            self.last_edit = None;
        }
    }

    pub fn redo(&mut self) {
        if let Some(p) = self.redo.pop() {
            self.undo.push(std::mem::replace(&mut self.profile, p));
            self.last_edit = None;
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.profile != self.saved
    }

    /// Writes what changed since the last save: changed layers, `deck.toml`, and
    /// removes the files of deleted layers. Returns a summary for the status bar.
    pub fn save(&mut self) -> std::io::Result<String> {
        let mut written = 0;
        for (name, layer) in &self.profile.layers {
            let before = self.saved.layers.get(name);
            if before != Some(layer) && !layer.generated {
                self.profile.save_layer(name)?;
                written += 1;
                // A generated layer converted to a written one: its script
                // would make the profile ambiguous; keep it aside.
                if before.is_some_and(|l| l.generated) {
                    let script = self.profile.layer_script_path(name);
                    let mut bak = script.clone().into_os_string();
                    bak.push(".bak");
                    match std::fs::rename(&script, &bak) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        let mut removed = 0;
        for (name, layer) in &self.saved.layers {
            if !self.profile.layers.contains_key(name) && !layer.generated {
                match std::fs::remove_file(self.profile.layer_path(name)) {
                    Ok(()) => removed += 1,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
        if self.profile.settings != self.saved.settings {
            self.profile.save_settings()?;
            written += 1;
        }
        self.saved = self.profile.clone();
        self.last_edit = None;
        Ok(match (written, removed) {
            (0, 0) => "rien à enregistrer".into(),
            (w, 0) => format!("{w} fichier(s) enregistré(s)"),
            (0, r) => format!("{r} fichier(s) de calque supprimé(s)"),
            (w, r) => format!("{w} fichier(s) enregistré(s), {r} supprimé(s)"),
        })
    }

    /// Replaces the document with what is on disk; the undo history is kept, so a
    /// reload can be undone.
    pub fn reload(&mut self, profile: Profile) {
        if profile != self.profile {
            self.undo
                .push(std::mem::replace(&mut self.profile, profile.clone()));
            self.redo.clear();
        }
        self.saved = profile;
        self.last_edit = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deckoder_model::{Button, Pos};

    #[test]
    fn new_profile_is_written_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("neuf");
        let mut p = Profile {
            dir: dir.clone(),
            settings: Default::default(),
            layers: Default::default(),
        };
        p.add_layer("Main").unwrap();
        p.settings.stack.push("Main".into());
        let mut d = Document::new(p);
        assert!(d.is_dirty());
        d.save().unwrap();
        assert!(!d.is_dirty());
        let back = Profile::load(&dir).unwrap();
        assert_eq!(back.settings.stack, ["Main"]);
        assert!(back.layers.contains_key("Main"));
    }

    fn doc() -> (tempfile::TempDir, Document) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("layers")).unwrap();
        std::fs::write(
            tmp.path().join("deck.toml"),
            "# réglages\nstack = [\"Main\"]\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("layers/Main.toml"),
            "# calque principal\nfill = [\"1,1-1,8\"]\n",
        )
        .unwrap();
        let d = Document::load(tmp.path()).unwrap();
        (tmp, d)
    }

    #[test]
    fn coalesced_edits_undo_in_one_step() {
        let (_t, mut d) = doc();
        for t in ["a", "ab", "abc"] {
            d.edit("text 1,1", |p| {
                let b = p
                    .layers
                    .get_mut("Main")
                    .unwrap()
                    .buttons
                    .entry(Pos::new(0, 0))
                    .or_default();
                b.appearance.text = Some(t.into());
            });
        }
        assert!(d.is_dirty());
        d.undo();
        assert!(!d.is_dirty());
        assert!(!d.can_undo());
        d.redo();
        assert_eq!(
            d.profile.layers["Main"].buttons[&Pos::new(0, 0)]
                .appearance
                .text
                .as_deref(),
            Some("abc")
        );
    }

    #[test]
    fn no_op_edit_adds_no_step() {
        let (_t, mut d) = doc();
        d.edit("", |_| {});
        assert!(!d.can_undo());
    }

    #[test]
    fn save_writes_changed_files_and_removes_deleted_layers() {
        let (tmp, mut d) = doc();
        d.edit("", |p| {
            p.add_layer("Dev").unwrap();
            p.layers
                .get_mut("Main")
                .unwrap()
                .buttons
                .insert(Pos::new(0, 1), Button::default());
        });
        let msg = d.save().unwrap();
        assert_eq!(msg, "2 fichier(s) enregistré(s)");
        assert!(!d.is_dirty());
        let main = std::fs::read_to_string(tmp.path().join("layers/Main.toml")).unwrap();
        assert!(main.starts_with("# calque principal"), "{main}");
        assert!(tmp.path().join("layers/Dev.toml").exists());

        d.edit("", |p| {
            p.remove_layer("Dev");
        });
        assert_eq!(d.save().unwrap(), "1 fichier(s) de calque supprimé(s)");
        assert!(!tmp.path().join("layers/Dev.toml").exists());
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    #[test]
    fn converted_generated_layer_is_written_and_its_script_kept_aside() {
        let (tmp, _) = doc();
        std::fs::write(tmp.path().join("layers/Gen.luau"), "return {}\n").unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        assert!(d.profile.layers["Gen"].generated);
        // Saving never writes a generated layer.
        assert_eq!(d.save().unwrap(), "rien à enregistrer");
        d.edit("", |p| {
            let l = p.layers.get_mut("Gen").unwrap();
            l.generated = false;
            l.buttons.insert(Pos::new(0, 0), Button::default());
        });
        d.save().unwrap();
        assert!(tmp.path().join("layers/Gen.toml").exists());
        assert!(!tmp.path().join("layers/Gen.luau").exists());
        assert!(tmp.path().join("layers/Gen.luau.bak").exists());
        let p = Profile::load(tmp.path()).unwrap();
        assert!(!p.layers["Gen"].generated);
        assert_eq!(p.layers["Gen"].buttons.len(), 1);
    }
}
