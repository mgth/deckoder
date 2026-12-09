//! The profile being edited: undo history and saving.
//!
//! Every change is written to disk shortly after it is made ([`Document::autosave`]),
//! undo and redo included: the undo history is what lets the user go back.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use deckoder_model::{LoadError, Profile};

/// Edits of the same kind closer than this share one undo step (typing a label,
/// dragging a slider).
const COALESCE: Duration = Duration::from_millis(800);
const MAX_UNDO: usize = 200;
/// Quiet time after a change before it is written: typing a label writes once,
/// not at every key.
pub const AUTOSAVE_DELAY: Duration = Duration::from_millis(500);
/// Wait before trying again after a failed write.
const RETRY_DELAY: Duration = Duration::from_secs(5);

pub struct Document {
    pub profile: Profile,
    /// The profile as it is on disk.
    saved: Profile,
    undo: Vec<Profile>,
    redo: Vec<Profile>,
    last_edit: Option<(String, Instant)>,
    /// When the profile may be written: set by each change, pushed back by a
    /// failed write. `None` once written.
    save_at: Option<Instant>,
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
            save_at: None,
        })
    }

    /// A profile that is not on disk yet: everything is written at the first save,
    /// which waits for a first change.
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
            save_at: None,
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
        self.changed();
    }

    fn changed(&mut self) {
        self.save_at = Some(Instant::now() + AUTOSAVE_DELAY);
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
            self.changed();
        }
    }

    pub fn redo(&mut self) {
        if let Some(p) = self.redo.pop() {
            self.undo.push(std::mem::replace(&mut self.profile, p));
            self.last_edit = None;
            self.changed();
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.profile != self.saved
    }

    /// The profile as last written or read.
    pub fn saved(&self) -> &Profile {
        &self.saved
    }

    /// Time left before [`Document::autosave`] writes, if a change waits.
    pub fn autosave_in(&self) -> Option<Duration> {
        let at = self.save_at.filter(|_| self.is_dirty())?;
        Some(at.saturating_duration_since(Instant::now()))
    }

    /// Writes the profile once the last change is [`AUTOSAVE_DELAY`] old. `None`
    /// when there was nothing to write yet. A failed write is tried again later.
    pub fn autosave(&mut self) -> Option<std::io::Result<String>> {
        if self.autosave_in()? > Duration::ZERO {
            return None;
        }
        let result = self.save();
        if result.is_err() {
            self.save_at = Some(Instant::now() + RETRY_DELAY);
        }
        Some(result)
    }

    /// Writes what changed since the last save: changed layers, `deck.toml`, and
    /// sets aside the files of deleted layers. Returns a summary for the status
    /// bar. Coming back to a former state (undo) puts back what was set aside.
    pub fn save(&mut self) -> std::io::Result<String> {
        let mut written = 0;
        for (name, layer) in &self.profile.layers {
            let before = self.saved.layers.get(name);
            if before == Some(layer) {
                continue;
            }
            if layer.generated {
                // A conversion undone: the script comes back and the written
                // layer goes aside, or the profile would be ambiguous.
                if before.is_some_and(|l| !l.generated) {
                    set_aside(&self.profile.layer_path(name))?;
                    restore(&self.profile.layer_script_path(name))?;
                    written += 1;
                }
                continue;
            }
            if before.is_none() {
                // A deleted layer back (undo): its file, comments included.
                restore(&self.profile.layer_path(name))?;
            }
            self.profile.save_layer(name)?;
            written += 1;
            // A generated layer converted to a written one: its script would
            // make the profile ambiguous; keep it aside.
            if before.is_some_and(|l| l.generated) {
                set_aside(&self.profile.layer_script_path(name))?;
            }
        }
        let mut removed = 0;
        for (name, layer) in &self.saved.layers {
            if !self.profile.layers.contains_key(name) && !layer.generated {
                set_aside(&self.profile.layer_path(name))?;
                removed += 1;
            }
        }
        if self.profile.settings != self.saved.settings {
            self.profile.save_settings()?;
            written += 1;
        }
        self.saved = self.profile.clone();
        self.save_at = None;
        Ok(match (written, removed) {
            (0, 0) => "profil à jour".into(),
            (w, 0) => format!("{w} fichier(s) enregistré(s)"),
            (0, r) => format!("{r} calque(s) supprimé(s), fichier gardé en .bak"),
            (w, r) => format!("{w} fichier(s) enregistré(s), {r} calque(s) supprimé(s)"),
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
        self.save_at = None;
    }
}

/// `path` with `.bak` appended: where a file set aside goes.
fn bak_path(path: &Path) -> PathBuf {
    let mut bak = path.as_os_str().to_owned();
    bak.push(".bak");
    bak.into()
}

/// Renames `path` to `<path>.bak`, which the profile does not read; a missing
/// file is not an error.
fn set_aside(path: &Path) -> std::io::Result<()> {
    match std::fs::rename(path, bak_path(path)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Puts back a file set aside by [`set_aside`], unless `path` exists.
fn restore(path: &Path) -> std::io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    match std::fs::rename(bak_path(path), path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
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
        assert_eq!(
            d.save().unwrap(),
            "1 calque(s) supprimé(s), fichier gardé en .bak"
        );
        assert!(!tmp.path().join("layers/Dev.toml").exists());
        assert!(tmp.path().join("layers/Dev.toml.bak").exists());
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    fn set_text(d: &mut Document, key: &str, text: &str) {
        d.edit(key, |p| {
            p.layers
                .get_mut("Main")
                .unwrap()
                .buttons
                .entry(Pos::new(0, 0))
                .or_default()
                .appearance
                .text = Some(text.into());
        });
    }

    fn text_on_disk(dir: &Path) -> Option<String> {
        Profile::load(dir).unwrap().layers["Main"]
            .buttons
            .get(&Pos::new(0, 0))?
            .appearance
            .text
            .clone()
    }

    /// Lets the autosave delay run out.
    fn wait_autosave(d: &mut Document) -> Option<std::io::Result<String>> {
        if let Some(left) = d.autosave_in() {
            std::thread::sleep(left);
        }
        d.autosave()
    }

    #[test]
    fn autosave_waits_for_a_quiet_moment() {
        let (tmp, mut d) = doc();
        assert!(d.autosave_in().is_none());
        set_text(&mut d, "t", "a");
        assert!(d.autosave().is_none(), "too early");
        assert_eq!(text_on_disk(tmp.path()), None);
        wait_autosave(&mut d).unwrap().unwrap();
        assert!(!d.is_dirty());
        assert_eq!(text_on_disk(tmp.path()).as_deref(), Some("a"));
        assert!(d.autosave().is_none(), "nothing left to write");
    }

    #[test]
    fn every_undo_level_is_written_and_redo_too() {
        let (tmp, mut d) = doc();
        for t in ["un", "deux", "trois"] {
            // Separate steps: no shared key.
            set_text(&mut d, "", t);
            wait_autosave(&mut d).unwrap().unwrap();
        }
        assert_eq!(text_on_disk(tmp.path()).as_deref(), Some("trois"));
        for expected in [Some("deux"), Some("un"), None] {
            d.undo();
            wait_autosave(&mut d).unwrap().unwrap();
            assert_eq!(text_on_disk(tmp.path()).as_deref(), expected);
        }
        assert!(!d.can_undo());
        d.redo();
        d.redo();
        wait_autosave(&mut d).unwrap().unwrap();
        assert_eq!(text_on_disk(tmp.path()).as_deref(), Some("deux"));
        // Undo restores the file as it was, comments included.
        let main = std::fs::read_to_string(tmp.path().join("layers/Main.toml")).unwrap();
        assert!(main.starts_with("# calque principal"), "{main}");
    }

    #[test]
    fn autosave_keeps_typing_in_one_undo_step() {
        let (tmp, mut d) = doc();
        set_text(&mut d, "t", "a");
        wait_autosave(&mut d).unwrap().unwrap();
        // Typing goes on after the write: still the same step.
        set_text(&mut d, "t", "ab");
        wait_autosave(&mut d).unwrap().unwrap();
        d.undo();
        assert!(!d.can_undo());
        wait_autosave(&mut d).unwrap().unwrap();
        assert_eq!(text_on_disk(tmp.path()), None);
    }

    #[test]
    fn undone_layer_deletion_gets_its_file_back() {
        let (tmp, mut d) = doc();
        d.edit("", |p| {
            p.remove_layer("Main");
        });
        wait_autosave(&mut d).unwrap().unwrap();
        assert!(!tmp.path().join("layers/Main.toml").exists());
        d.undo();
        wait_autosave(&mut d).unwrap().unwrap();
        let main = std::fs::read_to_string(tmp.path().join("layers/Main.toml")).unwrap();
        assert!(main.starts_with("# calque principal"), "{main}");
        assert!(!tmp.path().join("layers/Main.toml.bak").exists());
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    #[test]
    fn failed_autosave_is_tried_again_later() {
        let tmp = tempfile::tempdir().unwrap();
        // The profile directory cannot be created: a file is in the way.
        let blocker = tmp.path().join("fichier");
        std::fs::write(&blocker, "").unwrap();
        let mut p = Profile {
            dir: blocker.join("profil"),
            settings: Default::default(),
            layers: Default::default(),
        };
        p.settings.stack.push("Main".into());
        let mut d = Document::new(p);
        d.edit("", |p| p.settings.stack.push("Dev".into()));
        assert!(wait_autosave(&mut d).unwrap().is_err());
        assert!(d.is_dirty());
        assert!(d.autosave().is_none(), "no retry at once");
        assert!(d.autosave_in().unwrap() > Duration::from_secs(1));
    }

    #[test]
    fn converted_generated_layer_is_written_and_its_script_kept_aside() {
        let (tmp, _) = doc();
        std::fs::write(tmp.path().join("layers/Gen.luau"), "return {}\n").unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        assert!(d.profile.layers["Gen"].generated);
        // Saving never writes a generated layer.
        assert_eq!(d.save().unwrap(), "profil à jour");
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

        // Undoing the conversion gives the script back.
        d.undo();
        d.save().unwrap();
        assert!(tmp.path().join("layers/Gen.luau").exists());
        assert!(!tmp.path().join("layers/Gen.toml").exists());
        assert!(Profile::load(tmp.path()).unwrap().layers["Gen"].generated);
    }
}
