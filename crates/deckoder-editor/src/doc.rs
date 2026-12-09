//! The profile being edited: undo history and saving.
//!
//! Every change is written to disk shortly after it is made ([`Document::autosave`]),
//! undo and redo included: the undo history is what lets the user go back.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use deckoder_model::{EditError, LoadError, Profile};

/// Edits of the same kind closer than this share one undo step (typing a label,
/// dragging a slider).
const COALESCE: Duration = Duration::from_millis(800);
const MAX_UNDO: usize = 200;
/// Quiet time after a change before it is written: typing a label writes once,
/// not at every key.
pub const AUTOSAVE_DELAY: Duration = Duration::from_millis(500);
/// Wait before trying again after a failed write.
const RETRY_DELAY: Duration = Duration::from_secs(5);

/// Identity of each layer, by name. A renamed layer keeps its identity, so that
/// saving renames its file instead of writing a new one.
type Ids = BTreeMap<String, u64>;

/// Parameters of kind `layer`, by script: they name a layer, and follow its
/// renaming.
pub type LayerParams = HashMap<String, Vec<String>>;

pub struct Document {
    pub profile: Profile,
    ids: Ids,
    /// The profile as it is on disk, and the identities of its layers.
    saved: Profile,
    saved_ids: Ids,
    next_id: u64,
    undo: Vec<(Profile, Ids)>,
    redo: Vec<(Profile, Ids)>,
    last_edit: Option<(String, Instant)>,
    /// When the profile may be written: set by each change, pushed back by a
    /// failed write. `None` once written.
    save_at: Option<Instant>,
    /// Layers whose file was set aside as `<name>.toml.bak` (deleted, or a
    /// conversion undone), by identity: the file comes back with them on undo.
    aside: HashMap<u64, String>,
}

impl Document {
    pub fn load(dir: &Path) -> Result<Self, LoadError> {
        let profile = Profile::load(dir)?;
        let mut d = Self::with_saved(profile.clone(), profile);
        d.saved_ids = d.ids.clone();
        Ok(d)
    }

    /// A profile that is not on disk yet: everything is written at the first save,
    /// which waits for a first change.
    pub fn new(profile: Profile) -> Self {
        let saved = Profile {
            dir: profile.dir.clone(),
            settings: Default::default(),
            layers: Default::default(),
        };
        Self::with_saved(profile, saved)
    }

    fn with_saved(profile: Profile, saved: Profile) -> Self {
        let mut d = Self {
            profile,
            ids: Ids::new(),
            saved,
            saved_ids: Ids::new(),
            next_id: 0,
            undo: Vec::new(),
            redo: Vec::new(),
            last_edit: None,
            save_at: None,
            aside: HashMap::new(),
        };
        d.sync_ids();
        d
    }

    /// Gives an identity to new layers and forgets those of removed ones.
    fn sync_ids(&mut self) {
        let layers = &self.profile.layers;
        self.ids.retain(|n, _| layers.contains_key(n));
        for name in layers.keys() {
            if !self.ids.contains_key(name) {
                self.ids.insert(name.clone(), self.next_id);
                self.next_id += 1;
            }
        }
    }

    /// Applies an edit as one undo step. Consecutive edits with the same `key`
    /// within a short delay are merged into one step; an empty key never merges.
    pub fn edit(&mut self, key: &str, f: impl FnOnce(&mut Profile)) {
        self.apply(key, |p, _| f(p));
    }

    fn apply(&mut self, key: &str, f: impl FnOnce(&mut Profile, &mut Ids)) {
        let before = (self.profile.clone(), self.ids.clone());
        f(&mut self.profile, &mut self.ids);
        self.sync_ids();
        if self.profile == before.0 && self.ids == before.1 {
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

    /// Renames a layer and every reference to it, the parameters of kind
    /// `layer` included. Its file is renamed at the next save.
    pub fn rename_layer(
        &mut self,
        old: &str,
        new: &str,
        layer_params: &LayerParams,
    ) -> Result<(), EditError> {
        let mut p = self.profile.clone();
        p.rename_layer(old, new)?;
        rename_layer_params(&mut p, old, new, layer_params);
        self.apply("", |profile, ids| {
            *profile = p;
            if let Some(id) = ids.remove(old) {
                ids.insert(new.to_owned(), id);
            }
        });
        Ok(())
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo(&mut self) {
        if let Some((p, ids)) = self.undo.pop() {
            let p = std::mem::replace(&mut self.profile, p);
            let ids = std::mem::replace(&mut self.ids, ids);
            self.redo.push((p, ids));
            self.last_edit = None;
            self.changed();
        }
    }

    pub fn redo(&mut self) {
        if let Some((p, ids)) = self.redo.pop() {
            let p = std::mem::replace(&mut self.profile, p);
            let ids = std::mem::replace(&mut self.ids, ids);
            self.undo.push((p, ids));
            self.last_edit = None;
            self.changed();
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.profile != self.saved || self.ids != self.saved_ids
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

    /// The saved name each layer comes from: the layer with the same identity,
    /// or else the saved layer of the same name that no other layer comes from.
    fn origins(&self) -> BTreeMap<String, String> {
        let saved_by_id: HashMap<u64, &String> =
            self.saved_ids.iter().map(|(n, id)| (*id, n)).collect();
        let current: HashSet<u64> = self.ids.values().copied().collect();
        self.profile
            .layers
            .keys()
            .filter_map(|name| {
                let from = self
                    .ids
                    .get(name)
                    .and_then(|id| saved_by_id.get(id).copied())
                    .or_else(|| {
                        self.saved_ids
                            .get_key_value(name)
                            .filter(|(_, id)| !current.contains(id))
                            .map(|(n, _)| n)
                    })?;
                Some((name.clone(), from.clone()))
            })
            .collect()
    }

    /// Writes what changed since the last save: renamed layers keep their file
    /// (comments and permissions included), changed layers are merged into it,
    /// `deck.toml`, and the files of deleted layers are set aside as `.bak`.
    /// Returns a summary for the status bar. Coming back to a former state
    /// (undo) puts back what was set aside.
    pub fn save(&mut self) -> std::io::Result<String> {
        let origins = self.origins();
        let is_file = |p: &Profile, name: &str| p.layers.get(name).is_some_and(|l| !l.generated);
        let moves: Vec<(String, String)> = origins
            .iter()
            .filter(|(to, from)| {
                to != from && is_file(&self.saved, from) && is_file(&self.profile, to)
            })
            .map(|(to, from)| (from.clone(), to.clone()))
            .collect();
        // Never over a file the profile did not read.
        for (_, to) in &moves {
            let path = self.profile.layer_path(to);
            if path.exists() && !is_file(&self.saved, to) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("{} existe déjà", path.display()),
                ));
            }
        }

        let mut removed = 0;
        let kept: HashSet<&String> = origins.values().collect();
        for (name, layer) in &self.saved.layers {
            if !kept.contains(name) && !layer.generated {
                set_aside(&self.profile.layer_path(name))?;
                if let Some(id) = self.saved_ids.get(name) {
                    self.aside.insert(*id, name.clone());
                }
                removed += 1;
            }
        }
        move_files(
            &moves
                .iter()
                .map(|(from, to)| (self.profile.layer_path(from), self.profile.layer_path(to)))
                .collect::<Vec<_>>(),
        )?;

        let mut written = 0;
        for (name, layer) in &self.profile.layers {
            let from = origins.get(name);
            let before = from.and_then(|n| self.saved.layers.get(n));
            if before == Some(layer) {
                continue;
            }
            let id = self.ids.get(name).copied();
            if layer.generated {
                // A conversion undone: the script comes back and the written
                // layer goes aside, or the profile would be ambiguous.
                if let Some(from) = from
                    && before.is_some_and(|l| !l.generated)
                {
                    set_aside(&self.profile.layer_path(from))?;
                    if let Some(id) = id {
                        self.aside.insert(id, from.clone());
                    }
                    restore(
                        &self.profile.layer_script_path(name),
                        &self.profile.layer_script_path(name),
                    )?;
                    written += 1;
                }
                continue;
            }
            // A layer back by undo: its file, comments included.
            if let Some(old) = id.and_then(|id| self.aside.remove(&id)) {
                restore(
                    &self.profile.layer_path(&old),
                    &self.profile.layer_path(name),
                )?;
            }
            self.profile.save_layer(name)?;
            written += 1;
            // A generated layer converted to a written one: its script would
            // make the profile ambiguous; keep it aside.
            if let Some(from) = from
                && before.is_some_and(|l| l.generated)
            {
                set_aside(&self.profile.layer_script_path(from))?;
            }
        }
        if self.profile.settings != self.saved.settings {
            self.profile.save_settings()?;
            written += 1;
        }
        self.saved = self.profile.clone();
        self.saved_ids = self.ids.clone();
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
            let p = std::mem::replace(&mut self.profile, profile.clone());
            self.undo.push((p, self.ids.clone()));
            self.redo.clear();
        }
        // A layer on disk keeps the identity it had when last saved.
        let mut ids = Ids::new();
        for name in profile.layers.keys() {
            let id = match self.saved_ids.get(name) {
                Some(id) => *id,
                None => {
                    self.next_id += 1;
                    self.next_id - 1
                }
            };
            ids.insert(name.clone(), id);
        }
        self.ids = ids.clone();
        self.saved_ids = ids;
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

/// Puts the file `aside` set aside by [`set_aside`] back, as `to`, unless `to`
/// exists.
fn restore(aside: &Path, to: &Path) -> std::io::Result<()> {
    if to.exists() {
        return Ok(());
    }
    match std::fs::rename(bak_path(aside), to) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Renames files, through temporary names when a destination is also the
/// source of another move (two layers swapping names).
fn move_files(moves: &[(std::path::PathBuf, std::path::PathBuf)]) -> std::io::Result<()> {
    let crossed = moves
        .iter()
        .any(|(_, to)| moves.iter().any(|(from, _)| from == to));
    if !crossed {
        for (from, to) in moves {
            std::fs::rename(from, to)?;
        }
        return Ok(());
    }
    let tmp: Vec<_> = moves
        .iter()
        .enumerate()
        .map(|(i, (from, _))| from.with_file_name(format!(".deckoder-renommage-{i}.tmp")))
        .collect();
    for ((from, _), t) in moves.iter().zip(&tmp) {
        std::fs::rename(from, t)?;
    }
    for ((_, to), t) in moves.iter().zip(&tmp) {
        std::fs::rename(t, to)?;
    }
    Ok(())
}

/// Points the parameters of kind `layer` that name `old` to `new`.
fn rename_layer_params(profile: &mut Profile, old: &str, new: &str, layer_params: &LayerParams) {
    for layer in profile.layers.values_mut().filter(|l| !l.generated) {
        for button in layer.buttons.values_mut() {
            let Some(names) = button.script.as_ref().and_then(|s| layer_params.get(s)) else {
                continue;
            };
            for n in names {
                if let Some(v) = button.params.get_mut(n)
                    && v.as_str() == Some(old)
                {
                    *v = toml::Value::String(new.to_owned());
                }
            }
        }
    }
}

/// Names of the layers in which a button refers to `name`: through an action,
/// an active style, or a parameter of kind `layer`.
pub fn layers_referring_to(
    profile: &Profile,
    name: &str,
    layer_params: &LayerParams,
) -> Vec<String> {
    let mut refs = profile.layers_referring_to(name);
    for layer in profile.layers.values() {
        let by_param = layer.buttons.values().any(|b| {
            b.script
                .as_ref()
                .and_then(|s| layer_params.get(s))
                .is_some_and(|names| {
                    names
                        .iter()
                        .any(|n| b.params.get(n).and_then(toml::Value::as_str) == Some(name))
                })
        });
        if by_param && !refs.contains(&layer.name) {
            refs.push(layer.name.clone());
        }
    }
    refs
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

    /// A new layer named like a deleted one starts from a new file.
    #[test]
    fn new_layer_does_not_take_a_deleted_file() {
        let (tmp, mut d) = doc();
        d.edit("", |p| {
            p.remove_layer("Main");
        });
        d.save().unwrap();
        d.edit("", |p| p.add_layer("Main").unwrap());
        d.save().unwrap();
        let main = std::fs::read_to_string(tmp.path().join("layers/Main.toml")).unwrap();
        assert!(!main.contains("calque principal"), "{main}");
        assert!(tmp.path().join("layers/Main.toml.bak").exists());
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

    /// A renamed layer keeps its file: comments and permissions survive, and
    /// the edits made since are merged into it. Undoing renames it back.
    #[test]
    fn renamed_layer_keeps_its_file() {
        use std::os::unix::fs::PermissionsExt;
        let (tmp, mut d) = doc();
        let main = tmp.path().join("layers/Main.toml");
        std::fs::set_permissions(&main, std::fs::Permissions::from_mode(0o600)).unwrap();
        d.rename_layer("Main", "Principal", &LayerParams::new())
            .unwrap();
        d.edit("", |p| {
            p.layers
                .get_mut("Principal")
                .unwrap()
                .buttons
                .insert(Pos::new(0, 1), Button::default());
        });
        d.save().unwrap();
        assert!(!main.exists());
        let renamed = tmp.path().join("layers/Principal.toml");
        let text = std::fs::read_to_string(&renamed).unwrap();
        assert!(text.starts_with("# calque principal"), "{text}");
        assert!(text.contains("buttons"), "{text}");
        let mode = std::fs::metadata(&renamed).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);

        // Back to the name before the rename, after the save.
        d.undo();
        d.undo();
        d.save().unwrap();
        assert!(!renamed.exists());
        let text = std::fs::read_to_string(&main).unwrap();
        assert!(text.starts_with("# calque principal"), "{text}");
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    /// Two layers swapping their names swap their files.
    #[test]
    fn swapped_layer_names_swap_files() {
        let (tmp, _) = doc();
        std::fs::write(tmp.path().join("layers/Dev.toml"), "# dev\n").unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        let none = LayerParams::new();
        d.rename_layer("Main", "Tmp", &none).unwrap();
        d.rename_layer("Dev", "Main", &none).unwrap();
        d.rename_layer("Tmp", "Dev", &none).unwrap();
        d.save().unwrap();
        let read = |n: &str| std::fs::read_to_string(tmp.path().join(n)).unwrap();
        assert!(read("layers/Dev.toml").starts_with("# calque principal"));
        assert!(read("layers/Main.toml").starts_with("# dev"));
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    /// A parameter of kind `layer` follows the renaming of its layer, and
    /// counts as a reference to it.
    #[test]
    fn layer_params_follow_renaming() {
        let (_t, mut d) = doc();
        d.edit("", |p| {
            p.add_layer("Proxmox").unwrap();
            let b = p
                .layers
                .get_mut("Main")
                .unwrap()
                .buttons
                .entry(Pos::new(0, 0))
                .or_default();
            b.script = Some("pve".into());
            b.params
                .insert("calque".into(), toml::Value::String("Proxmox".into()));
            b.params
                .insert("titre".into(), toml::Value::String("Proxmox".into()));
        });
        let params = LayerParams::from([("pve".to_string(), vec!["calque".to_string()])]);
        assert_eq!(
            layers_referring_to(&d.profile, "Proxmox", &params),
            ["Main"]
        );
        assert!(layers_referring_to(&d.profile, "Proxmox", &LayerParams::new()).is_empty());
        d.rename_layer("Proxmox", "PVE", &params).unwrap();
        let b = &d.profile.layers["Main"].buttons[&Pos::new(0, 0)];
        assert_eq!(b.params["calque"].as_str(), Some("PVE"));
        // Not of kind `layer`: left alone.
        assert_eq!(b.params["titre"].as_str(), Some("Proxmox"));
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

        // Undoing the conversion gives the script back; redoing it, the file.
        std::fs::write(
            tmp.path().join("layers/Gen.toml"),
            "# écrit à la main\n[buttons.\"1,1\"]\n",
        )
        .unwrap();
        d.reload(Profile::load(tmp.path()).unwrap());
        d.undo();
        d.save().unwrap();
        assert!(tmp.path().join("layers/Gen.luau").exists());
        assert!(!tmp.path().join("layers/Gen.toml").exists());
        assert!(Profile::load(tmp.path()).unwrap().layers["Gen"].generated);
        d.redo();
        d.save().unwrap();
        let text = std::fs::read_to_string(tmp.path().join("layers/Gen.toml")).unwrap();
        assert!(text.starts_with("# écrit à la main"), "{text}");
        assert!(!tmp.path().join("layers/Gen.luau").exists());
    }
}
