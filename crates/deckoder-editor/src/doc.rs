//! The profile being edited: undo history and saving.
//!
//! Every change is written to disk shortly after it is made ([`Document::autosave`]),
//! undo and redo included: the undo history is what lets the user go back.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use deckoder_model::{Button, EditError, LAYERS_DIR, LoadError, Profile, SCRIPT_EXT};

use crate::code::{LAYER_TEMPLATE, Scripts, confined, confined_dir};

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

/// A parameter of kind `layer` that a script declares: it names a layer, and
/// follows its renaming.
#[derive(Clone, Debug, PartialEq)]
pub struct LayerParam {
    pub name: String,
    /// The layer named when the button leaves the parameter out.
    pub default: Option<String>,
}

impl LayerParam {
    /// The layer the parameter names for `button`: its own value, or else the
    /// default.
    fn value<'a>(&'a self, button: &'a Button) -> Option<&'a str> {
        match button.params.get(&self.name) {
            Some(v) => v.as_str(),
            None => self.default.as_deref(),
        }
    }
}

/// Parameters of kind `layer`, by script.
pub type LayerParams = HashMap<String, Vec<LayerParam>>;

pub struct Document {
    pub profile: Profile,
    ids: Ids,
    /// The profile as it is on disk, and the identities of its layers.
    saved: Profile,
    saved_ids: Ids,
    next_id: u64,
    undo: Vec<Step>,
    redo: Vec<Step>,
    /// The generators on disk when the current state was last there: set
    /// for a state left by a reload, so that coming back to it writes back
    /// the generators the reload lost, in the revision it had.
    gens: Gens,
    last_edit: Option<(String, Instant)>,
    /// Generators kept aside in this session: the name of their layer, its
    /// identity when known, their text and permissions. A layer that comes
    /// back generated (undo, redo) has its script written again from there.
    archived: Vec<(String, Option<u64>, Vec<u8>, u32)>,
    /// When the profile may be written: set by each change, pushed back by a
    /// failed write. `None` once written.
    save_at: Option<Instant>,
    /// Files of written layers kept aside in this session (deleted, a
    /// conversion undone, or replaced by a layer of the same name), by
    /// identity of their layer: a layer that comes back written (undo, redo)
    /// gets its file again, comments and permissions included.
    archived_files: HashMap<u64, ArchivedFile>,
    /// Layers, and the settings, to write at the next save even if they look
    /// saved: the user kept their version over a change made on disk.
    /// With the text to write them onto (the version last read), if any.
    forced: HashMap<String, Option<String>>,
    force_settings: Option<Option<String>>,
    /// A save wrote generators back, or made backups: the preview must read
    /// the profile again.
    restored: bool,
    /// Files of the profile that saves wrote, moved or removed since last
    /// asked: the editor's own changes, not changes from elsewhere.
    touched: Vec<PathBuf>,
    /// The profile was read from disk, or written there once.
    on_disk: bool,
}

/// Text and permissions of generators, by layer name.
pub type Generators = BTreeMap<String, (Vec<u8>, u32)>;

/// The generators a state of the history needs, when the disk lost them.
type Gens = Option<Rc<Generators>>;

/// A state of the history.
type Step = (Profile, Ids, Gens);

/// A layer file kept aside.
#[derive(Clone, Debug)]
enum ArchivedFile {
    /// Its bytes and permissions.
    File(Vec<u8>, u32),
    /// A symbolic link, by its target: removed, never followed.
    Link(PathBuf),
}

impl Document {
    pub fn load(dir: &Path) -> Result<Self, LoadError> {
        let profile = Profile::load(dir)?;
        let mut d = Self::with_saved(profile.clone(), profile);
        d.saved_ids = d.ids.clone();
        d.on_disk = true;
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
            gens: None,
            last_edit: None,
            archived: Vec::new(),
            save_at: None,
            archived_files: HashMap::new(),
            forced: HashMap::new(),
            force_settings: None,
            restored: false,
            touched: Vec::new(),
            on_disk: false,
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
        let before = (self.profile.clone(), self.ids.clone(), self.gens.clone());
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
            self.push_undo(before);
        }
        self.redo.clear();
        self.last_edit = Some((key.to_owned(), Instant::now()));
        self.changed();
    }

    fn changed(&mut self) {
        self.save_at = Some(Instant::now() + AUTOSAVE_DELAY);
    }

    /// One more undo step, the oldest dropped past [`MAX_UNDO`], and with it
    /// what only it could bring back.
    fn push_undo(&mut self, step: Step) {
        self.undo.push(step);
        if self.undo.len() > MAX_UNDO {
            self.undo.remove(0);
            self.prune_archives();
        }
    }

    /// Frees the layer files and generators kept in memory for identities
    /// that neither the profile nor the history can bring back.
    fn prune_archives(&mut self) {
        let reachable: HashSet<u64> = self
            .ids
            .values()
            .chain(
                self.undo
                    .iter()
                    .chain(&self.redo)
                    .flat_map(|(_, i, _)| i.values()),
            )
            .copied()
            .collect();
        self.archived_files.retain(|id, _| reachable.contains(id));
        self.archived
            .retain(|(_, id, _, _)| id.is_none_or(|id| reachable.contains(&id)));
    }

    /// Writes these layers, and the settings if `settings`, at the next save,
    /// even if they look saved: the user keeps their version over what
    /// changed on disk.
    ///
    /// Each comes with the text it is written onto: the version the editor
    /// last read, whose comments and unknown keys stay; none, a whole new
    /// file.
    pub fn force(
        &mut self,
        layers: impl IntoIterator<Item = (String, Option<String>)>,
        settings: Option<Option<String>>,
    ) {
        // A base chosen before stays until written: a failed attempt may
        // have left the other version on disk since.
        for (name, base) in layers {
            if self.profile.layers.get(&name).is_some_and(|l| !l.generated) {
                self.forced.entry(name).or_insert(base);
            }
        }
        if self.force_settings.is_none() {
            self.force_settings = settings;
        }
        self.changed();
    }

    /// The layer `name` as last saved or read.
    pub fn saved_layer(&self, name: &str) -> Option<&deckoder_model::Layer> {
        self.saved.layers.get(name)
    }

    /// A new profile, never written: nothing of it is on disk yet.
    pub fn is_new(&self) -> bool {
        !self.on_disk
    }

    /// The layers whose files (`.toml`, or the generator) the next save
    /// writes, moves or removes.
    pub fn pending_layers(&self) -> BTreeSet<String> {
        self.profile
            .layers
            .keys()
            .chain(self.saved.layers.keys())
            .filter(|n| {
                self.profile.layers.get(*n) != self.saved.layers.get(*n)
                    || self.ids.get(*n) != self.saved_ids.get(*n)
                    || self.forced.contains_key(*n)
            })
            .cloned()
            .collect()
    }

    /// Whether the next save writes `deck.toml`.
    pub fn settings_pending(&self) -> bool {
        self.force_settings.is_some() || self.profile.settings != self.saved.settings
    }

    /// Takes changes made on disk to files no save of the editor is about to
    /// write: the layers `layers` and, if `settings`, the settings, as `disk`
    /// has them. Every state of the history that still had them as last
    /// saved gets the new version too, so that undoing the user's own edits
    /// does not undo a change made elsewhere; a state the user changed them
    /// in keeps its version.
    pub fn merge_disk(&mut self, disk: &Profile, layers: &BTreeSet<String>, settings: bool) {
        for name in layers {
            let old = self.saved.layers.get(name).cloned();
            let new = disk.layers.get(name).cloned();
            if old == new {
                continue;
            }
            // The layer is found by identity in each state: it may have
            // another name there (renamed since).
            let saved_id = self.saved_ids.get(name).copied();
            let id = saved_id.unwrap_or_else(|| {
                self.next_id += 1;
                self.next_id - 1
            });
            let states = std::iter::once((&mut self.profile, &mut self.ids)).chain(
                self.undo
                    .iter_mut()
                    .chain(self.redo.iter_mut())
                    .map(|(p, i, _)| (p, i)),
            );
            for (p, ids) in states {
                let here = match (&old, saved_id) {
                    (Some(old), Some(sid)) => {
                        let Some(n) = ids.iter().find(|(_, i)| **i == sid).map(|(n, _)| n.clone())
                        else {
                            continue;
                        };
                        let mut was = old.clone();
                        was.name = n.clone();
                        if p.layers.get(&n) != Some(&was) {
                            continue;
                        }
                        n
                    }
                    // New on disk: added where the name is free.
                    _ if p.layers.contains_key(name) => continue,
                    _ => name.clone(),
                };
                match &new {
                    Some(l) => {
                        let mut l = l.clone();
                        l.name = here.clone();
                        p.layers.insert(here.clone(), l);
                        ids.insert(here, id);
                    }
                    None => {
                        p.layers.remove(&here);
                        ids.remove(&here);
                    }
                }
            }
            match new {
                Some(l) => {
                    self.saved.layers.insert(name.clone(), l);
                    self.saved_ids.insert(name.clone(), id);
                }
                None => {
                    self.saved.layers.remove(name);
                    self.saved_ids.remove(name);
                }
            }
        }
        if settings && self.saved.settings != disk.settings {
            let old = std::mem::replace(&mut self.saved.settings, disk.settings.clone());
            let states = std::iter::once(&mut self.profile).chain(
                self.undo
                    .iter_mut()
                    .chain(self.redo.iter_mut())
                    .map(|(p, _, _)| p),
            );
            for p in states {
                if p.settings == old {
                    p.settings = disk.settings.clone();
                }
            }
        }
    }

    /// The generated layer `name`, just added, has its generator on disk
    /// already: the layer counts as saved, so that undoing its creation, or
    /// converting it, takes that file aside.
    pub fn adopt_generated(&mut self, name: &str) {
        // A layer of that name still saved keeps its file and identity
        // until the save takes them aside.
        if let (Some(l), Some(id)) = (self.profile.layers.get(name), self.ids.get(name))
            && l.generated
            && !self.saved.layers.contains_key(name)
        {
            self.saved.layers.insert(name.to_owned(), l.clone());
            self.saved_ids.insert(name.to_owned(), *id);
        }
    }

    /// The files saves wrote, moved or removed since the last call, even
    /// those of a save that failed half-way.
    pub fn take_touched(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.touched)
    }

    /// Whether the last saves wrote generators back (undo of a conversion) or
    /// made backups: files the preview's scripts may read or list. Cleared
    /// by the call.
    pub fn take_restored(&mut self) -> bool {
        std::mem::take(&mut self.restored)
    }

    /// Renames a layer and every reference to it, the parameters of kind
    /// `layer` included: a button that names it through the script's default
    /// gets the new name as its own value. Its file is renamed at the next
    /// save. Generated layers are left to their scripts.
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
        if let Some((p, ids, gens)) = self.undo.pop() {
            let p = std::mem::replace(&mut self.profile, p);
            let ids = std::mem::replace(&mut self.ids, ids);
            let gens = std::mem::replace(&mut self.gens, gens);
            self.redo.push((p, ids, gens));
            self.last_edit = None;
            self.changed();
        }
    }

    pub fn redo(&mut self) {
        if let Some((p, ids, gens)) = self.redo.pop() {
            let p = std::mem::replace(&mut self.profile, p);
            let ids = std::mem::replace(&mut self.ids, ids);
            let gens = std::mem::replace(&mut self.gens, gens);
            self.undo.push((p, ids, gens));
            self.last_edit = None;
            self.changed();
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.profile != self.saved
            || self.ids != self.saved_ids
            || !self.forced.is_empty()
            || self.force_settings.is_some()
    }

    /// Time left before [`Document::autosave`] writes, if a change waits.
    pub fn autosave_in(&self) -> Option<Duration> {
        let at = self.save_at.filter(|_| self.is_dirty())?;
        Some(at.saturating_duration_since(Instant::now()))
    }

    /// Writes the profile once the last change is [`AUTOSAVE_DELAY`] old, as
    /// [`Document::save`] does. `None` when there was nothing to write yet. A
    /// failed write is tried again later.
    pub fn autosave(
        &mut self,
        generators: &HashMap<String, String>,
    ) -> Option<std::io::Result<String>> {
        if self.autosave_in()? > Duration::ZERO {
            return None;
        }
        let result = self.save(generators);
        if result.is_err() {
            self.save_at = Some(Instant::now() + RETRY_DELAY);
        }
        Some(result)
    }

    /// The saved name each layer comes from: the saved layer with the same
    /// identity.
    fn origins(&self) -> BTreeMap<String, String> {
        let saved_by_id: HashMap<u64, &String> =
            self.saved_ids.iter().map(|(n, id)| (*id, n)).collect();
        self.profile
            .layers
            .keys()
            .filter_map(|name| {
                // By identity only: a layer that takes the name of another
                // one has a file of its own, the other's goes aside first.
                let from = self
                    .ids
                    .get(name)
                    .and_then(|id| saved_by_id.get(id).copied())?;
                Some((name.clone(), from.clone()))
            })
            .collect()
    }

    /// The identity of the layer `name` in the nearest state of the history,
    /// before or after the current one, where it is generated.
    fn past_identity(&self, name: &str) -> Option<u64> {
        let generated = |(p, ids, _): &Step| {
            p.layers
                .get(name)
                .is_some_and(|l| l.generated)
                .then(|| ids.get(name).copied())
                .flatten()
        };
        let nth_last = |v: &[Step], i: usize| {
            let j = v.len().checked_sub(i + 1)?;
            generated(&v[j])
        };
        (0..self.undo.len().max(self.redo.len()))
            .find_map(|i| nth_last(&self.undo, i).or_else(|| nth_last(&self.redo, i)))
    }

    /// Writes what changed since the last save: renamed layers keep their file
    /// (comments and permissions included), changed layers are merged into it,
    /// `deck.toml`, and the files of deleted layers are kept aside
    /// (`.toml.bak`, or `.toml.bak.<n>` when that name is taken), to come back
    /// with their layer on undo. The script
    /// of a generated layer converted to a written one, or deleted, is kept
    /// aside (`.luau.bak`, or `.luau.bak.<n>` when that name is taken), with
    /// its unsaved text from `generators` (by layer name) when it has some.
    /// Each layer ends with the file of what it is, never both: a generated
    /// layer that took the name of a written one removes its file, and one
    /// that comes back (undo, redo) has its kept-aside script written again.
    /// Returns a summary for the status bar.
    ///
    /// Each step done on disk is recorded at once as saved: after a failure
    /// half way, saving again goes on from there, and undoing knows which
    /// files moved or went away.
    pub fn save(&mut self, generators: &HashMap<String, String>) -> std::io::Result<String> {
        let origins = self.origins();
        let is_file = |p: &Profile, name: &str| p.layers.get(name).is_some_and(|l| !l.generated);
        let is_generated =
            |p: &Profile, name: &str| p.layers.get(name).is_some_and(|l| l.generated);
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

        // Generators whose layer leaves, by identity, found on the saved state
        // as read, before any file moves or is written: a move or a new layer
        // may take the name of the generator, and replace it in `self.saved`.
        // A generator leaves when its layer is converted to a written one,
        // deleted, or replaced by another layer of the same name. Its script
        // goes aside first, under a backup name of its own, so that no written
        // layer ever sits next to a generator of the same name, even after a
        // failure further on. When another generated layer took the name, the
        // script is copied instead: the editor showed that layer what it read
        // from the file, and its unsaved text, if any, is written there next.
        let leaving: Vec<String> = self
            .saved
            .layers
            .iter()
            .filter(|(name, l)| {
                l.generated
                    && !(is_generated(&self.profile, name)
                        && self.saved_ids.get(*name) == self.ids.get(*name))
            })
            .map(|(name, _)| name.clone())
            .collect();
        // Unsaved generators that no saved one accounts for: their layer was
        // generated only since the last save, and is no longer (converted,
        // deleted, or its creation undone).
        let orphans: Vec<(&String, &String)> = generators
            .iter()
            .filter(|(name, _)| !is_generated(&self.profile, name) && !leaving.contains(name))
            .collect();
        // Generated layers whose script is neither on disk nor unsaved get it
        // back from what was kept aside for their identity.
        let mut restore = Vec::new();
        for (name, _) in self.profile.layers.iter().filter(|(_, l)| l.generated) {
            let script = self.profile.layer_script_path(name);
            if std::fs::symlink_metadata(&script).is_ok() {
                continue;
            }
            // The revision this state had on disk when a reload left it,
            // else the generator kept aside for its identity. Written back
            // even when the editor holds unsaved text for it: that text is
            // saved over it by Ctrl+S, keeping its permissions.
            let id = self.ids.get(name).copied();
            let kept = self
                .gens
                .as_ref()
                .and_then(|g| g.get(name))
                .map(|(t, m)| (t, m))
                .or_else(|| {
                    self.archived
                        .iter()
                        .rev()
                        .find(|(_, i, _, _)| i.is_some() && *i == id)
                        .map(|(_, _, text, mode)| (text, mode))
                });
            match kept {
                Some((text, mode)) => restore.push((name.clone(), script, text.clone(), *mode)),
                None if generators.contains_key(name) => {}
                None => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!(
                            "{} introuvable : le calque généré « {name} » serait perdu ; ouvrez son script pour le recréer",
                            generator_display(name)
                        ),
                    ));
                }
            }
        }
        // Every generator this save reads, writes or keeps aside stays in the
        // profile, checked before anything changes.
        let touched = leaving
            .iter()
            .chain(orphans.iter().map(|(n, _)| *n))
            .chain(restore.iter().map(|(n, _, _, _)| n))
            .chain(generators.keys().filter(|n| is_generated(&self.profile, n)));
        for name in touched {
            confined(&self.profile.dir, &self.profile.layer_script_path(name)).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("{} : {e}", generator_display(name)),
                )
            })?;
        }

        let mut aside = Vec::new();
        for name in &leaving {
            let script = self.profile.layer_script_path(name);
            let replaced = is_generated(&self.profile, name);
            // The unsaved text is the latest version of a generator that
            // leaves; a generated layer that took its name shows that text
            // as its own, and keeps it.
            let text = generators
                .get(name)
                .filter(|_| !replaced)
                .map(|t| t.as_bytes());
            self.touched.push(script.clone());
            if let Some((bak, data, mode)) =
                set_aside(&self.profile.dir, &script, text, None, replaced)?
            {
                self.archived
                    .push((name.clone(), self.saved_ids.get(name).copied(), data, mode));
                aside.push((script, bak));
            }
            if replaced {
                self.saved
                    .layers
                    .insert(name.clone(), self.profile.layers[name].clone());
                if let Some(id) = self.ids.get(name) {
                    self.saved_ids.insert(name.clone(), *id);
                }
            } else {
                self.saved.layers.remove(name);
                self.saved_ids.remove(name);
            }
        }
        for (name, text) in orphans {
            let id = self.past_identity(name);
            // Unsaved text of a generator kept aside: the permissions of the
            // generator it was typed for.
            let mode = self
                .archived
                .iter()
                .rev()
                .find(|(n, i, _, _)| (id.is_some() && *i == id) || n == name)
                .map_or_else(default_mode, |(_, _, _, m)| *m);
            let entry = (name.clone(), id, text.as_bytes().to_vec(), mode);
            if self.archived.contains(&entry) {
                continue;
            }
            // The text of a new generator, untouched, needs no backup.
            if text != LAYER_TEMPLATE {
                let script = self.profile.layer_script_path(name);
                if let Some((bak, _, _)) = set_aside(
                    &self.profile.dir,
                    &script,
                    Some(text.as_bytes()),
                    Some(mode),
                    true,
                )? {
                    aside.push((script, bak));
                }
            }
            self.archived.push(entry);
        }
        // Layers that come from a generator have no file yet, whatever now has
        // the name of that generator.
        let converted: HashSet<&String> = origins
            .iter()
            .filter(|(_, from)| leaving.contains(from))
            .map(|(to, _)| to)
            .collect();

        // A written file stays only for a written layer that comes from it:
        // a generated layer that took its name (or the converted layer whose
        // conversion was undone) has its script instead.
        let mut removed = 0;
        let kept: HashSet<&String> = origins
            .iter()
            .filter(|(to, _)| is_file(&self.profile, to))
            .map(|(_, from)| from)
            .collect();
        let gone: Vec<String> = self
            .saved
            .layers
            .iter()
            .filter(|(name, layer)| !kept.contains(name) && !layer.generated)
            .map(|(name, _)| name.clone())
            .collect();
        for name in gone {
            let path = self.profile.layer_path(&name);
            let id = self.saved_ids.get(&name).copied();
            self.touched.push(path.clone());
            if keep_file_aside(
                &self.profile.dir,
                &mut self.archived_files,
                &path,
                id,
                &mut aside,
            )? {
                removed += 1;
            }
            self.saved.layers.remove(&name);
            self.saved_ids.remove(&name);
        }
        let paths: Vec<_> = moves
            .iter()
            .map(|(from, to)| (self.profile.layer_path(from), self.profile.layer_path(to)))
            .collect();
        self.touched
            .extend(paths.iter().flat_map(|(a, b)| [a.clone(), b.clone()]));
        move_files(&paths)?;
        let renamed = moves.len();
        // The saved layers now have their new names; taken out first, for the
        // names they swap.
        let taken: Vec<_> = moves
            .iter()
            .map(|(from, to)| {
                let layer = self.saved.layers.remove(from);
                (to, layer, self.saved_ids.remove(from))
            })
            .collect();
        for (to, layer, id) in taken {
            if let Some(mut layer) = layer {
                layer.name = to.clone();
                self.saved.layers.insert(to.clone(), layer);
            }
            if let Some(id) = id {
                self.saved_ids.insert(to.clone(), id);
            }
        }

        let mut written = 0;
        let mut linked = Vec::new();
        for (name, layer) in &self.profile.layers {
            // A moved layer comes from its own name now.
            let from = origins.get(name).map(|f| {
                if moves.iter().any(|(_, to)| to == name) {
                    name
                } else {
                    f
                }
            });
            // A converted layer has no file yet, whatever now has the name of
            // its generator.
            let before = from
                .filter(|_| !converted.contains(name) && !self.forced.contains_key(name))
                .and_then(|n| self.saved.layers.get(n));
            if before == Some(layer) || layer.generated {
                continue;
            }
            // A layer back by undo or redo: its own file, comments included.
            // The file under its name may be another identity's (the name was
            // reused): that one goes aside first.
            self.touched.push(self.profile.layer_path(name));
            let id = self.ids.get(name).copied();
            if let Some(id) = id
                && let Some(archived) = self.archived_files.get(&id).cloned()
            {
                let path = self.profile.layer_path(name);
                let occupant = self.saved_ids.get(name).copied().filter(|o| *o != id);
                let there = std::fs::symlink_metadata(&path).is_ok();
                if there && occupant.is_some() {
                    keep_file_aside(
                        &self.profile.dir,
                        &mut self.archived_files,
                        &path,
                        occupant,
                        &mut aside,
                    )?;
                }
                if !there || occupant.is_some() {
                    put_back(&self.profile.dir, &path, &archived)?;
                    // A link comes back as it is: never written through nor
                    // replaced, the layer is what its target holds now.
                    if matches!(archived, ArchivedFile::Link(_)) {
                        linked.push(name.clone());
                        continue;
                    }
                }
            }
            if let Some(base) = self.forced.get(name) {
                // The user's version, onto the text last read: nothing kept
                // of the file it replaces, which may not even read.
                let path = self.profile.layer_path(name);
                std::fs::create_dir_all(path.parent().expect("layer path has a parent"))?;
                deckoder_model::write_atomic(
                    &path,
                    deckoder_model::layer_to_toml(layer, base.as_deref()).as_bytes(),
                )?;
            } else {
                self.profile.save_layer(name)?;
            }
            written += 1;
            self.saved.layers.insert(name.clone(), layer.clone());
            if let Some(id) = self.ids.get(name) {
                self.saved_ids.insert(name.clone(), *id);
            }
        }
        let mut restored = Vec::new();
        for (_, script, text, mode) in &restore {
            // The layer may come back to a profile where nothing was ever
            // written in its directory; `confined` has checked it.
            if let Some(dir) = script.parent() {
                std::fs::create_dir_all(dir)?;
            }
            self.touched.push(script.clone());
            match write_new(script, text, *mode) {
                Ok(()) => {
                    restored.push(script.clone());
                    self.restored = true;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        if let Some(base) = &self.force_settings {
            self.touched.push(self.profile.settings_path());
            std::fs::create_dir_all(&self.profile.dir)?;
            deckoder_model::write_atomic(
                &self.profile.settings_path(),
                deckoder_model::settings_to_toml(&self.profile.settings, base.as_deref())
                    .as_bytes(),
            )?;
            written += 1;
        } else if self.profile.settings != self.saved.settings {
            self.touched.push(self.profile.settings_path());
            self.profile.save_settings()?;
            written += 1;
        }
        // Layers back as links: what their target holds now.
        // A target that does not read leaves the layer as the editor had it.
        if !linked.is_empty()
            && let Ok(disk) = Profile::load(&self.profile.dir)
        {
            for name in &linked {
                match disk.layers.get(name) {
                    Some(l) => self.profile.layers.insert(name.clone(), l.clone()),
                    None => self.profile.layers.remove(name),
                };
            }
            self.sync_ids();
        }
        self.saved = self.profile.clone();
        self.saved_ids = self.ids.clone();
        self.save_at = None;
        self.on_disk = true;
        self.forced.clear();
        self.force_settings = None;
        // Backups made: a generator listing the profile sees them.
        self.restored |= !aside.is_empty();
        self.prune_archives();
        Ok(summary(written, renamed, removed, &aside, &restored))
    }

    /// Replaces the document with what is on disk; the undo history is kept, so a
    /// reload can be undone.
    ///
    /// `known` are the generators the editor last saw on disk: the states
    /// left behind need them if the reload loses one.
    pub fn reload(&mut self, profile: Profile, known: &Generators) {
        if profile != self.profile {
            let snapshot = Rc::new(known.clone());
            for (_, _, gens) in &mut self.undo {
                gens.get_or_insert_with(|| snapshot.clone());
            }
            let gens = self.gens.take().or(Some(snapshot));
            let p = std::mem::replace(&mut self.profile, profile.clone());
            let ids = self.ids.clone();
            self.push_undo((p, ids, gens));
            self.redo.clear();
        }
        self.gens = None;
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
        self.on_disk = true;
        self.last_edit = None;
        self.save_at = None;
        self.forced.clear();
        self.force_settings = None;
    }
}

/// Takes the file of a written layer out of profile `root`, keeping it for
/// identity `id` in `archived`: a file goes to a backup (`.bak`…) and its bytes
/// to memory, a symbolic link is removed and its target kept. False when there
/// was nothing.
fn keep_file_aside(
    root: &Path,
    archived: &mut HashMap<u64, ArchivedFile>,
    path: &Path,
    id: Option<u64>,
    aside: &mut Vec<(PathBuf, PathBuf)>,
) -> std::io::Result<bool> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let kept = if meta.file_type().is_symlink() {
        // The link itself is removed, never what it points to; its directory
        // must be the profile's own.
        confined_dir(root, path)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let target = std::fs::read_link(path)?;
        std::fs::remove_file(path)?;
        ArchivedFile::Link(target)
    } else {
        match set_aside(root, path, None, None, false)? {
            Some((bak, data, mode)) => {
                aside.push((path.to_owned(), bak));
                ArchivedFile::File(data, mode)
            }
            None => return Ok(false),
        }
    };
    if let Some(id) = id {
        archived.insert(id, kept);
    }
    Ok(true)
}

/// Takes the file `path` of profile `root` out of the profile, to a backup
/// of its own (`.bak`…); a link is removed, never followed. Returns the
/// backup, if any.
pub fn put_aside(root: &Path, path: &Path) -> std::io::Result<Option<PathBuf>> {
    let mut aside = Vec::new();
    keep_file_aside(root, &mut HashMap::new(), path, None, &mut aside)?;
    Ok(aside.pop().map(|(_, bak)| bak))
}

/// Replaces `path`, a file of the profile `root`, with `data` and exactly the
/// permissions `mode`, which it has before it takes the place of the old one.
pub fn replace_file(root: &Path, path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    use std::io::ErrorKind::{AlreadyExists, InvalidInput};
    confined_dir(root, path).map_err(|e| std::io::Error::new(InvalidInput, e))?;
    let dir = path.parent().expect("profile file has a parent");
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    for i in 0..1000 {
        let tmp = dir.join(format!(".deckoder-{name}.{}.{i}.tmp", std::process::id()));
        match write_new(&tmp, data, mode) {
            Ok(()) => {
                return std::fs::rename(&tmp, path).inspect_err(|_| {
                    let _ = std::fs::remove_file(&tmp);
                });
            }
            Err(e) if e.kind() == AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        AlreadyExists,
        "aucun nom temporaire libre",
    ))
}

/// The permissions of a new file, the umask applied.
fn default_mode() -> u32 {
    use std::os::unix::fs::PermissionsExt;
    deckoder_model::new_file_permissions().mode() & 0o777
}

/// Writes a layer file kept aside back at `path`, never over anything.
fn put_back(root: &Path, path: &Path, archived: &ArchivedFile) -> std::io::Result<()> {
    confined_dir(root, path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let done = match archived {
        ArchivedFile::File(data, mode) => write_new(path, data, *mode),
        ArchivedFile::Link(target) => std::os::unix::fs::symlink(target, path),
    };
    match done {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

/// Saves the profile, then the scripts. The unsaved text of a generator whose
/// layer leaves is kept aside by the first step; its buffer is dropped by the
/// second only, once that is done.
pub fn save_all(doc: &mut Document, scripts: &mut Scripts) -> std::io::Result<String> {
    let msg = doc.save(&scripts.generator_texts())?;
    let n = scripts.save(&doc.profile)?;
    Ok(match n {
        0 => msg,
        n if msg == "profil à jour" => format!("{n} script(s) enregistré(s)"),
        n => format!("{msg}, {n} script(s)"),
    })
}

/// The generator of layer `name`, relative to the profile.
fn generator_display(name: &str) -> String {
    format!("{LAYERS_DIR}/{name}.{SCRIPT_EXT}")
}

/// What a save did, for the status bar; `aside` lists the generators kept
/// aside, and their backups, `restored` the generators written back.
fn summary(
    written: usize,
    renamed: usize,
    removed: usize,
    aside: &[(PathBuf, PathBuf)],
    restored: &[PathBuf],
) -> String {
    let mut parts = Vec::new();
    if written > 0 {
        parts.push(format!("{written} fichier(s) enregistré(s)"));
    }
    if renamed > 0 {
        parts.push(format!("{renamed} calque(s) renommé(s)"));
    }
    if removed > 0 {
        parts.push(format!("{removed} calque(s) supprimé(s)"));
    }
    let file = |p: &PathBuf| {
        p.file_name().map_or_else(
            || p.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        )
    };
    for (script, bak) in aside {
        parts.push(format!("{} gardé en {}", file(script), file(bak)));
    }
    for script in restored {
        parts.push(format!("{} rétabli", file(script)));
    }
    if parts.is_empty() {
        "profil à jour".into()
    } else {
        parts.join(", ")
    }
}

/// Puts the generator `script` of the profile `root` aside under a backup
/// name nothing has yet: `<script>.bak`, else `<script>.bak.1`, `.bak.2`… so
/// that an earlier backup is never replaced. The backup holds `text`, the
/// unsaved text of the generator, when given, else a copy of the script. The
/// script is then removed, unless `keep`. Neither the directory nor the script
/// may be a symbolic link: nothing is read, created or removed through one.
/// Returns the backup and what it holds, or `None` when there is nothing to
/// keep.
fn set_aside(
    root: &Path,
    script: &Path,
    text: Option<&[u8]>,
    mode: Option<u32>,
    keep: bool,
) -> std::io::Result<Option<(PathBuf, Vec<u8>, u32)>> {
    use std::io::ErrorKind::{AlreadyExists, InvalidInput, NotFound};
    use std::os::unix::fs::PermissionsExt;
    confined(root, script).map_err(|e| std::io::Error::new(InvalidInput, e))?;
    let meta = match std::fs::symlink_metadata(script) {
        Ok(m) => Some(m),
        Err(e) if e.kind() == NotFound => None,
        Err(e) => return Err(e),
    };
    let data = match (text, &meta) {
        (Some(t), _) => t.to_vec(),
        (None, Some(_)) => std::fs::read(script)?,
        (None, None) => return Ok(None),
    };
    let mode = mode.unwrap_or_else(|| {
        meta.as_ref()
            .map_or_else(default_mode, |m| m.permissions().mode() & 0o777)
    });
    // A generator never saved may be archived before anything else was
    // written in its directory, in a profile that has none yet. `confined`
    // has checked that it is the profile's own (and no link).
    if let Some(dir) = script.parent() {
        std::fs::create_dir_all(dir)?;
    }
    for i in 0..1000 {
        let mut bak = script.as_os_str().to_owned();
        bak.push(if i == 0 {
            ".bak".to_owned()
        } else {
            format!(".bak.{i}")
        });
        let bak = PathBuf::from(bak);
        match write_new(&bak, &data, mode) {
            Ok(()) => {
                if !keep && meta.is_some() {
                    match std::fs::remove_file(script) {
                        Err(e) if e.kind() != NotFound => return Err(e),
                        _ => {}
                    }
                }
                return Ok(Some((bak, data, mode)));
            }
            Err(e) if e.kind() == AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        AlreadyExists,
        format!("{} : aucun nom de sauvegarde libre", script.display()),
    ))
}

/// Creates `path` with `data`, never over anything nor through a symbolic
/// link, with no more permissions than `mode`.
fn write_new(path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)?;
    // The umask narrowed the mode at creation, never widened it: the file
    // gets exactly `mode` before any byte is in it.
    let exact = std::fs::Permissions::from_mode(mode);
    if let Err(e) = f
        .set_permissions(exact)
        .and_then(|()| f.write_all(data))
        .and_then(|()| f.sync_all())
    {
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(())
}

/// Renames files, through temporary names when a destination is also the
/// source of another move (two layers swapping names). All or nothing: when a
/// rename fails, those done are undone.
fn move_files(moves: &[(PathBuf, PathBuf)]) -> std::io::Result<()> {
    let crossed = moves
        .iter()
        .any(|(_, to)| moves.iter().any(|(from, _)| from == to));
    let steps: Vec<(PathBuf, PathBuf)> = if crossed {
        let mut tmp = Vec::new();
        let mut i = 0;
        for (from, _) in moves {
            // A name nothing has, not even what an earlier failure left.
            let t = loop {
                let t = from.with_file_name(format!(".deckoder-renommage-{i}.tmp"));
                i += 1;
                if std::fs::symlink_metadata(&t).is_err() {
                    break t;
                }
            };
            tmp.push(t);
        }
        let there = moves
            .iter()
            .zip(&tmp)
            .map(|((from, _), t)| (from.clone(), t.clone()));
        let back = moves
            .iter()
            .zip(&tmp)
            .map(|((_, to), t)| (t.clone(), to.clone()));
        there.chain(back).collect()
    } else {
        moves.to_vec()
    };
    for (i, (from, to)) in steps.iter().enumerate() {
        if let Err(e) = std::fs::rename(from, to) {
            let mut message = format!("{} → {} : {e}", from.display(), to.display());
            for (from, to) in steps[..i].iter().rev() {
                if let Err(e) = std::fs::rename(to, from) {
                    message.push_str(&format!(
                        " ; {} n'a pas pu revenir en {} : {e}",
                        to.display(),
                        from.display()
                    ));
                }
            }
            return Err(std::io::Error::new(e.kind(), message));
        }
    }
    Ok(())
}

/// Points the parameters of kind `layer` that name `old`, by value or by
/// default, to `new`.
fn rename_layer_params(profile: &mut Profile, old: &str, new: &str, layer_params: &LayerParams) {
    for layer in profile.layers.values_mut().filter(|l| !l.generated) {
        for button in layer.buttons.values_mut() {
            let Some(params) = button.script.as_ref().and_then(|s| layer_params.get(s)) else {
                continue;
            };
            for p in params {
                if p.value(button) == Some(old) {
                    button
                        .params
                        .insert(p.name.clone(), toml::Value::String(new.to_owned()));
                }
            }
        }
    }
}

/// Whether a parameter of kind `layer` of `button` names `layer`, by value or
/// by default.
fn names_by_param(button: &Button, layer: &str, layer_params: &LayerParams) -> bool {
    button
        .script
        .as_ref()
        .and_then(|s| layer_params.get(s))
        .is_some_and(|params| params.iter().any(|p| p.value(button) == Some(layer)))
}

/// Names of the layers in which a button refers to `name`: through an action,
/// an active style, or a parameter of kind `layer`. `profile` should hold the
/// content of the generated layers, as the deck shows them.
pub fn layers_referring_to(
    profile: &Profile,
    name: &str,
    layer_params: &LayerParams,
) -> Vec<String> {
    let mut refs = profile.layers_referring_to(name);
    for layer in profile.layers.values() {
        let by_param = layer
            .buttons
            .values()
            .any(|b| names_by_param(b, name, layer_params));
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
        d.save(&HashMap::new()).unwrap();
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
        let msg = d.save(&HashMap::new()).unwrap();
        assert_eq!(msg, "2 fichier(s) enregistré(s)");
        assert!(!d.is_dirty());
        let main = std::fs::read_to_string(tmp.path().join("layers/Main.toml")).unwrap();
        assert!(main.starts_with("# calque principal"), "{main}");
        assert!(tmp.path().join("layers/Dev.toml").exists());

        d.edit("", |p| {
            p.remove_layer("Dev");
        });
        assert_eq!(
            d.save(&HashMap::new()).unwrap(),
            "1 calque(s) supprimé(s), Dev.toml gardé en Dev.toml.bak"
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
        d.autosave(&HashMap::new())
    }

    #[test]
    fn autosave_waits_for_a_quiet_moment() {
        let (tmp, mut d) = doc();
        assert!(d.autosave_in().is_none());
        set_text(&mut d, "t", "a");
        assert!(d.autosave(&HashMap::new()).is_none(), "too early");
        assert_eq!(text_on_disk(tmp.path()), None);
        wait_autosave(&mut d).unwrap().unwrap();
        assert!(!d.is_dirty());
        assert_eq!(text_on_disk(tmp.path()).as_deref(), Some("a"));
        assert!(
            d.autosave(&HashMap::new()).is_none(),
            "nothing left to write"
        );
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
        // The backup stays, as those of the generators do.
        assert!(tmp.path().join("layers/Main.toml.bak").exists());
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    /// A new layer named like a deleted one starts from a new file.
    #[test]
    fn new_layer_does_not_take_a_deleted_file() {
        let (tmp, mut d) = doc();
        d.edit("", |p| {
            p.remove_layer("Main");
        });
        d.save(&HashMap::new()).unwrap();
        d.edit("", |p| p.add_layer("Main").unwrap());
        d.save(&HashMap::new()).unwrap();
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
        assert!(d.autosave(&HashMap::new()).is_none(), "no retry at once");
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
        d.save(&HashMap::new()).unwrap();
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
        d.save(&HashMap::new()).unwrap();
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
        d.save(&HashMap::new()).unwrap();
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
        let params = LayerParams::from([(
            "pve".to_string(),
            vec![LayerParam {
                name: "calque".into(),
                default: None,
            }],
        )]);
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

    /// A button that names a layer through the default of its script keeps
    /// naming it once renamed, and counts as a reference to it.
    #[test]
    fn layer_param_defaults_follow_renaming() {
        let (_t, mut d) = doc();
        d.edit("", |p| {
            p.add_layer("Proxmox").unwrap();
            let main = p.layers.get_mut("Main").unwrap();
            for (col, calque) in [(0, None), (1, Some("Main"))] {
                let b = main.buttons.entry(Pos::new(0, col)).or_default();
                b.script = Some("pve".into());
                if let Some(c) = calque {
                    b.params
                        .insert("calque".into(), toml::Value::String(c.into()));
                }
            }
        });
        let params = LayerParams::from([(
            "pve".to_string(),
            vec![LayerParam {
                name: "calque".into(),
                default: Some("Proxmox".into()),
            }],
        )]);
        assert_eq!(
            layers_referring_to(&d.profile, "Proxmox", &params),
            ["Main"]
        );
        d.rename_layer("Proxmox", "PVE", &params).unwrap();
        let buttons = &d.profile.layers["Main"].buttons;
        assert_eq!(
            buttons[&Pos::new(0, 0)].params["calque"].as_str(),
            Some("PVE")
        );
        assert_eq!(
            buttons[&Pos::new(0, 1)].params["calque"].as_str(),
            Some("Main")
        );
        // The default names no layer any more; nothing refers to it.
        assert!(layers_referring_to(&d.profile, "Proxmox", &params).is_empty());
    }

    /// Makes `deck.toml` unwritable (a directory in its place), runs `f`, then
    /// puts the file back.
    fn with_settings_unwritable(dir: &Path, f: impl FnOnce()) {
        let deck = dir.join("deck.toml");
        let text = std::fs::read(&deck).unwrap();
        std::fs::remove_file(&deck).unwrap();
        std::fs::create_dir(&deck).unwrap();
        f();
        std::fs::remove_dir(&deck).unwrap();
        std::fs::write(&deck, text).unwrap();
    }

    /// A save that fails after moving files can be done again, or undone:
    /// what moved or went away is known.
    #[test]
    fn save_resumes_after_a_partial_failure() {
        // A rename, saved again once the failure is gone.
        let (tmp, mut d) = doc();
        let none = LayerParams::new();
        d.rename_layer("Main", "New", &none).unwrap();
        with_settings_unwritable(tmp.path(), || {
            assert!(d.save(&HashMap::new()).is_err());
        });
        assert!(tmp.path().join("layers/New.toml").exists());
        d.save(&HashMap::new()).unwrap();
        assert!(!d.is_dirty());
        assert!(!tmp.path().join("layers/Main.toml").exists());
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);

        // A rename undone after the failure: the file comes back.
        let (tmp, mut d) = doc();
        d.rename_layer("Main", "New", &none).unwrap();
        with_settings_unwritable(tmp.path(), || {
            assert!(d.save(&HashMap::new()).is_err());
        });
        d.undo();
        d.save(&HashMap::new()).unwrap();
        assert!(!tmp.path().join("layers/New.toml").exists());
        let text = std::fs::read_to_string(tmp.path().join("layers/Main.toml")).unwrap();
        assert!(text.starts_with("# calque principal"), "{text}");
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);

        // Two names swapped.
        let (tmp, _) = doc();
        std::fs::write(tmp.path().join("layers/Dev.toml"), "# dev\n").unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        d.rename_layer("Main", "Tmp", &none).unwrap();
        d.rename_layer("Dev", "Main", &none).unwrap();
        d.rename_layer("Tmp", "Dev", &none).unwrap();
        d.edit("", |p| p.settings.stack = vec!["Dev".into()]);
        with_settings_unwritable(tmp.path(), || {
            assert!(d.save(&HashMap::new()).is_err());
        });
        d.save(&HashMap::new()).unwrap();
        let read = |n: &str| std::fs::read_to_string(tmp.path().join(n)).unwrap();
        assert!(read("layers/Dev.toml").starts_with("# calque principal"));
        assert!(read("layers/Main.toml").starts_with("# dev"));
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);

        // A deleted layer brought back after the failure is written again.
        let (tmp, _) = doc();
        std::fs::write(tmp.path().join("layers/Dev.toml"), "# dev\n").unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        d.edit("", |p| {
            p.remove_layer("Dev");
        });
        with_settings_unwritable(tmp.path(), || {
            // Nothing else to write: make the settings change too.
            d.edit("", |p| p.settings.stack = vec![]);
            assert!(d.save(&HashMap::new()).is_err());
        });
        assert!(!tmp.path().join("layers/Dev.toml").exists());
        d.undo();
        d.undo();
        d.save(&HashMap::new()).unwrap();
        assert!(tmp.path().join("layers/Dev.toml").exists());
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    /// Moves are all or nothing: a failed one puts the others back.
    #[test]
    fn failed_moves_are_undone() {
        let tmp = tempfile::tempdir().unwrap();
        let p = |n: &str| tmp.path().join(n);
        std::fs::write(p("a"), "a").unwrap();
        std::fs::write(p("b"), "b").unwrap();
        // b → c fails: c is a non-empty directory.
        std::fs::create_dir(p("c")).unwrap();
        std::fs::write(p("c/x"), "").unwrap();
        for moves in [
            vec![(p("a"), p("z")), (p("b"), p("c"))],
            vec![(p("a"), p("b")), (p("b"), p("c"))],
        ] {
            assert!(move_files(&moves).is_err());
            assert_eq!(std::fs::read_to_string(p("a")).unwrap(), "a");
            assert_eq!(std::fs::read_to_string(p("b")).unwrap(), "b");
            assert!(!p("z").exists());
            let left: Vec<_> = std::fs::read_dir(tmp.path())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(left.len(), 3, "{left:?}");
        }
    }

    #[test]
    fn converted_generated_layer_is_written_and_its_script_kept_aside() {
        let (tmp, _) = doc();
        std::fs::write(tmp.path().join("layers/Gen.luau"), "return {}\n").unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        assert!(d.profile.layers["Gen"].generated);
        // Saving never writes a generated layer.
        assert_eq!(d.save(&HashMap::new()).unwrap(), "profil à jour");
        d.edit("", |p| {
            let l = p.layers.get_mut("Gen").unwrap();
            l.generated = false;
            l.buttons.insert(Pos::new(0, 0), Button::default());
        });
        d.save(&HashMap::new()).unwrap();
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
        d.reload(Profile::load(tmp.path()).unwrap(), &Generators::new());
        d.undo();
        d.save(&HashMap::new()).unwrap();
        assert!(tmp.path().join("layers/Gen.luau").exists());
        assert!(!tmp.path().join("layers/Gen.toml").exists());
        assert!(Profile::load(tmp.path()).unwrap().layers["Gen"].generated);
        d.redo();
        d.save(&HashMap::new()).unwrap();
        let text = std::fs::read_to_string(tmp.path().join("layers/Gen.toml")).unwrap();
        assert!(text.starts_with("# écrit à la main"), "{text}");
        assert!(!tmp.path().join("layers/Gen.luau").exists());
    }

    /// The generator of a converted layer is found by the identity of the
    /// layer, even when its name has gone to another layer before the save:
    /// a renamed written layer, or a new one.
    #[test]
    fn converted_layer_script_is_kept_aside_when_its_name_is_reused() {
        let convert = |d: &mut Document| {
            d.edit("", |p| {
                p.layers.get_mut("Layout").unwrap().generated = false
            });
            d.rename_layer("Layout", "Zarchive", &LayerParams::new())
                .unwrap();
        };
        let loaded = || {
            let (tmp, _) = doc();
            std::fs::write(tmp.path().join("layers/Layout.luau"), "return {}\n").unwrap();
            let d = Document::load(tmp.path()).unwrap();
            assert!(d.profile.layers["Layout"].generated);
            (tmp, d)
        };
        let check = |tmp: &Path, d: &Document| {
            assert!(!tmp.join("layers/Layout.luau").exists());
            assert!(tmp.join("layers/Layout.luau.bak").exists());
            assert!(tmp.join("layers/Zarchive.toml").exists());
            assert_eq!(Profile::load(tmp).unwrap(), d.profile);
            assert!(!d.is_dirty());
        };

        // A written layer renamed to the freed name.
        let (tmp, mut d) = loaded();
        convert(&mut d);
        d.rename_layer("Main", "Layout", &LayerParams::new())
            .unwrap();
        d.save(&HashMap::new()).unwrap();
        check(tmp.path(), &d);
        let text = std::fs::read_to_string(tmp.path().join("layers/Layout.toml")).unwrap();
        assert!(text.starts_with("# calque principal"), "{text}");

        // A new layer under the freed name, written before the converted one.
        let (tmp, mut d) = loaded();
        convert(&mut d);
        d.edit("", |p| p.add_layer("Layout").unwrap());
        d.save(&HashMap::new()).unwrap();
        check(tmp.path(), &d);

        // The same, with a failure after the script was set aside: saving
        // again finishes the job.
        let (tmp, mut d) = loaded();
        convert(&mut d);
        d.rename_layer("Main", "Layout", &LayerParams::new())
            .unwrap();
        with_settings_unwritable(tmp.path(), || {
            assert!(d.save(&HashMap::new()).is_err());
        });
        assert!(Profile::load(tmp.path()).is_ok());
        d.save(&HashMap::new()).unwrap();
        check(tmp.path(), &d);
    }

    /// A generated layer, saved, then converted: helpers for the tests of the
    /// generator's identity.
    fn generated_layout(source: &str) -> (tempfile::TempDir, Document) {
        let (tmp, _) = doc();
        std::fs::write(tmp.path().join("layers/Layout.luau"), source).unwrap();
        let d = Document::load(tmp.path()).unwrap();
        assert!(d.profile.layers["Layout"].generated);
        (tmp, d)
    }

    fn read(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap()
    }

    /// A new generated layer under the name the converted one freed has its
    /// own generator: the script the editor read for it stays in place, and
    /// the converted layer's origin is still kept aside.
    #[test]
    fn freed_generator_name_reused_by_a_new_generated_layer() {
        let old = "-- ancien générateur\nreturn {}\n";
        let (tmp, mut d) = generated_layout(old);
        d.edit("", |p| {
            p.layers.get_mut("Layout").unwrap().generated = false
        });
        d.rename_layer("Layout", "Archive", &LayerParams::new())
            .unwrap();
        d.edit("", |p| {
            p.add_layer("Layout").unwrap();
            p.layers.get_mut("Layout").unwrap().generated = true;
        });
        d.save(&HashMap::new()).unwrap();
        assert_eq!(read(tmp.path(), "layers/Layout.luau"), old);
        assert_eq!(read(tmp.path(), "layers/Layout.luau.bak"), old);
        let back = Profile::load(tmp.path()).unwrap();
        assert!(back.layers["Layout"].generated);
        assert!(!back.layers["Archive"].generated);
        assert_eq!(back, d.profile);
        assert!(!d.is_dirty());

        // The new layer leaves in turn: its generator goes aside too, without
        // replacing the first backup.
        d.undo();
        d.save(&HashMap::new()).unwrap();
        assert!(!tmp.path().join("layers/Layout.luau").exists());
        assert_eq!(read(tmp.path(), "layers/Layout.luau.bak"), old);
        assert_eq!(read(tmp.path(), "layers/Layout.luau.bak.1"), old);
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    /// A converted layer deleted before the save takes its generator with
    /// it, whether its name is taken again or not.
    #[test]
    fn deleted_converted_layer_takes_its_generator_aside() {
        let convert_and_delete = |d: &mut Document| {
            d.edit("", |p| {
                p.layers.get_mut("Layout").unwrap().generated = false
            });
            d.edit("", |p| {
                p.remove_layer("Layout");
            });
        };

        // A written layer renamed to the freed name.
        let (tmp, mut d) = generated_layout("return {}\n");
        convert_and_delete(&mut d);
        d.rename_layer("Main", "Layout", &LayerParams::new())
            .unwrap();
        d.save(&HashMap::new()).unwrap();
        assert!(!tmp.path().join("layers/Layout.luau").exists());
        assert!(tmp.path().join("layers/Layout.luau.bak").exists());
        assert!(read(tmp.path(), "layers/Layout.toml").starts_with("# calque principal"));
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);

        // A new written layer under the freed name.
        let (tmp, mut d) = generated_layout("return {}\n");
        convert_and_delete(&mut d);
        d.edit("", |p| p.add_layer("Layout").unwrap());
        d.save(&HashMap::new()).unwrap();
        assert!(!tmp.path().join("layers/Layout.luau").exists());
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);

        // Nothing under the name: the layer does not come back.
        let (tmp, mut d) = generated_layout("return {}\n");
        convert_and_delete(&mut d);
        d.save(&HashMap::new()).unwrap();
        assert!(!tmp.path().join("layers/Layout.luau").exists());
        assert!(tmp.path().join("layers/Layout.luau.bak").exists());
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    /// Each conversion keeps its generator under a backup name of its own:
    /// an earlier backup is never replaced, and the summary names it.
    #[test]
    fn second_conversion_keeps_the_first_backup() {
        let (tmp, mut d) = generated_layout("-- premier\nreturn {}\n");
        let convert = |d: &mut Document, to: &str| {
            d.edit("", |p| {
                p.layers.get_mut("Layout").unwrap().generated = false
            });
            d.rename_layer("Layout", to, &LayerParams::new()).unwrap();
            d.save(&HashMap::new()).unwrap()
        };
        let msg = convert(&mut d, "Archive");
        assert!(msg.contains("Layout.luau.bak"), "{msg}");
        // Another generator under the same name, converted in its turn.
        std::fs::write(
            tmp.path().join("layers/Layout.luau"),
            "-- second\nreturn {}\n",
        )
        .unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        let msg = convert(&mut d, "Archive2");
        assert!(msg.contains("Layout.luau.bak.1"), "{msg}");
        assert_eq!(
            read(tmp.path(), "layers/Layout.luau.bak"),
            "-- premier\nreturn {}\n"
        );
        assert_eq!(
            read(tmp.path(), "layers/Layout.luau.bak.1"),
            "-- second\nreturn {}\n"
        );
        assert!(!tmp.path().join("layers/Layout.luau").exists());
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    /// Converts the generated layer `name` to a written one, as the editor
    /// does.
    fn convert(d: &mut Document, name: &str) {
        d.edit("", |p| p.layers.get_mut(name).unwrap().generated = false);
    }

    /// Adds the generated layer `name` and opens its script, as the editor
    /// does, with `text` typed in it.
    fn new_generated(d: &mut Document, s: &mut Scripts, name: &str, text: &str) {
        d.edit("", |p| {
            p.add_layer(name).unwrap();
            p.layers.get_mut(name).unwrap().generated = true;
        });
        let script = crate::code::layer_script(name);
        s.open(&d.profile, &script).unwrap();
        s.set_text(&script, text);
    }

    /// A generator edited in the code panel, then converted (or deleted), is
    /// kept aside with the text typed, not the one on disk; so is one created
    /// and converted before it was ever saved. Its text is dropped from the
    /// editor only once its backup is written.
    #[test]
    fn converted_generator_keeps_its_unsaved_text() {
        let typed = "-- modifié\nreturn {}\n";
        for delete in [false, true] {
            let (tmp, mut d) = generated_layout("-- disque\nreturn {}\n");
            let mut s = Scripts::default();
            s.open(&d.profile, "layers/Layout").unwrap();
            s.set_text("layers/Layout", typed);
            convert(&mut d, "Layout");
            if delete {
                d.edit("", |p| {
                    p.remove_layer("Layout");
                });
            }
            let msg = save_all(&mut d, &mut s).unwrap();
            assert!(
                msg.contains("Layout.luau gardé en Layout.luau.bak"),
                "{msg}"
            );
            assert_eq!(read(tmp.path(), "layers/Layout.luau.bak"), typed);
            assert!(!tmp.path().join("layers/Layout.luau").exists());
            assert_eq!(tmp.path().join("layers/Layout.toml").exists(), !delete);
            assert!(!s.is_dirty() && !d.is_dirty());
            assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
        }

        // Created, typed in and converted before the first save.
        let (tmp, mut d) = doc();
        let mut s = Scripts::default();
        new_generated(&mut d, &mut s, "Neuf", typed);
        convert(&mut d, "Neuf");
        save_all(&mut d, &mut s).unwrap();
        assert_eq!(read(tmp.path(), "layers/Neuf.luau.bak"), typed);
        assert!(!tmp.path().join("layers/Neuf.luau").exists());
        assert!(tmp.path().join("layers/Neuf.toml").exists());
        assert!(!s.is_dirty() && !d.is_dirty());
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);

        // The same in a new profile, which has no layers/ directory yet.
        let (tmp, mut d) = doc();
        std::fs::remove_dir_all(tmp.path().join("layers")).unwrap();
        d.edit("", |p| {
            p.remove_layer("Main");
        });
        save_all(&mut d, &mut s).unwrap();
        assert!(!tmp.path().join("layers").exists());
        new_generated(&mut d, &mut s, "Neuf", typed);
        convert(&mut d, "Neuf");
        save_all(&mut d, &mut s).unwrap();
        assert_eq!(read(tmp.path(), "layers/Neuf.luau.bak"), typed);
        assert!(tmp.path().join("layers/Neuf.toml").exists());
        assert!(!s.is_dirty() && !d.is_dirty());
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);

        // A save that fails after the backup keeps the text in the editor;
        // saving again finishes without a second backup.
        let (tmp, mut d) = generated_layout("-- disque\nreturn {}\n");
        let mut s = Scripts::default();
        s.open(&d.profile, "layers/Layout").unwrap();
        s.set_text("layers/Layout", typed);
        convert(&mut d, "Layout");
        d.edit("", |p| p.settings.stack = vec![]);
        with_settings_unwritable(tmp.path(), || {
            assert!(save_all(&mut d, &mut s).is_err());
        });
        assert_eq!(read(tmp.path(), "layers/Layout.luau.bak"), typed);
        assert!(s.is_dirty());
        save_all(&mut d, &mut s).unwrap();
        assert!(!tmp.path().join("layers/Layout.luau.bak.1").exists());
        assert!(!s.is_dirty() && !d.is_dirty());
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    /// A written layer deleted, and a generated one created under its name
    /// before saving: the written file goes, the generator takes its place.
    #[test]
    fn generated_layer_takes_the_name_of_a_deleted_written_one() {
        let (tmp, _) = doc();
        std::fs::write(tmp.path().join("layers/Layout.toml"), "# écrit\n").unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        let mut s = Scripts::default();
        d.edit("", |p| {
            p.remove_layer("Layout");
        });
        new_generated(&mut d, &mut s, "Layout", "return {}\n");
        save_all(&mut d, &mut s).unwrap();
        assert!(!tmp.path().join("layers/Layout.toml").exists());
        assert_eq!(read(tmp.path(), "layers/Layout.luau"), "return {}\n");
        let back = Profile::load(tmp.path()).unwrap();
        assert!(back.layers["Layout"].generated);
        assert_eq!(back, d.profile);
        assert!(!d.is_dirty() && !s.is_dirty());
    }

    /// A generated layer that comes back after its generator was kept aside
    /// (its creation or its conversion undone, then redone) gets its script
    /// written again: nothing is lost on reload.
    #[test]
    fn generator_comes_back_with_its_layer() {
        let typed = "-- mon calque\nreturn {}\n";
        // Saved, creation undone and saved, redone and saved; and the same
        // without the first save.
        for saved_first in [true, false] {
            let (tmp, mut d) = doc();
            let mut s = Scripts::default();
            new_generated(&mut d, &mut s, "Neuf", typed);
            if saved_first {
                save_all(&mut d, &mut s).unwrap();
                assert_eq!(read(tmp.path(), "layers/Neuf.luau"), typed);
            }
            d.undo();
            save_all(&mut d, &mut s).unwrap();
            assert!(!tmp.path().join("layers/Neuf.luau").exists());
            assert_eq!(read(tmp.path(), "layers/Neuf.luau.bak"), typed);
            assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
            d.redo();
            assert!(d.is_dirty());
            let msg = save_all(&mut d, &mut s).unwrap();
            assert!(msg.contains("Neuf.luau rétabli"), "{msg}");
            assert_eq!(read(tmp.path(), "layers/Neuf.luau"), typed);
            let back = Profile::load(tmp.path()).unwrap();
            assert!(back.layers["Neuf"].generated);
            assert_eq!(back, d.profile);
            assert!(!d.is_dirty() && !s.is_dirty());
        }

        // In a new profile, with no layers/ directory: the first generator,
        // left as its template, created, undone and saved, then redone and
        // saved, is written back with its directory.
        let (tmp, mut d) = doc();
        d.edit("", |p| {
            p.remove_layer("Main");
        });
        let mut s = Scripts::default();
        save_all(&mut d, &mut s).unwrap();
        std::fs::remove_dir_all(tmp.path().join("layers")).unwrap();
        let template = crate::code::LAYER_TEMPLATE;
        new_generated(&mut d, &mut s, "Neuf", template);
        d.undo();
        save_all(&mut d, &mut s).unwrap();
        assert!(!tmp.path().join("layers").exists());
        d.redo();
        save_all(&mut d, &mut s).unwrap();
        assert_eq!(read(tmp.path(), "layers/Neuf.luau"), template);
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);

        // A conversion saved, then undone: the written file goes, the
        // generator comes back; redone, it goes aside again.
        let src = "-- disque\nreturn {}\n";
        let (tmp, mut d) = generated_layout(src);
        let mut s = Scripts::default();
        convert(&mut d, "Layout");
        save_all(&mut d, &mut s).unwrap();
        d.undo();
        save_all(&mut d, &mut s).unwrap();
        assert!(!tmp.path().join("layers/Layout.toml").exists());
        assert_eq!(read(tmp.path(), "layers/Layout.luau"), src);
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
        d.redo();
        save_all(&mut d, &mut s).unwrap();
        assert!(tmp.path().join("layers/Layout.toml").exists());
        assert!(!tmp.path().join("layers/Layout.luau").exists());
        assert_eq!(read(tmp.path(), "layers/Layout.luau.bak.1"), src);
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    /// A generated layer whose script is gone, with nothing kept aside for
    /// it, is not saved as if all were well: the save fails before writing.
    #[test]
    fn generated_layer_without_script_is_reported() {
        let (tmp, mut d) = generated_layout("return {}\n");
        std::fs::remove_file(tmp.path().join("layers/Layout.luau")).unwrap();
        d.edit("", |p| p.settings.stack = vec![]);
        let e = d.save(&HashMap::new()).unwrap_err();
        assert!(e.to_string().contains("introuvable"), "{e}");
        assert!(read(tmp.path(), "deck.toml").contains("Main"));
    }

    /// A generator that is a symbolic link, even to a file of the profile, is
    /// never kept aside: the save is refused before anything changes, the
    /// link and its target are left as they are.
    #[test]
    fn linked_generator_is_not_kept_aside() {
        use std::os::unix::fs::symlink;
        let (tmp, _) = doc();
        let layers = tmp.path().join("layers");
        std::fs::create_dir_all(layers.join("communs")).unwrap();
        std::fs::write(layers.join("communs/Layout.luau"), "return {}\n").unwrap();
        symlink("communs/Layout.luau", layers.join("Layout.luau")).unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        assert!(d.profile.layers["Layout"].generated);
        let mut s = Scripts::default();
        assert!(s.open(&d.profile, "layers/Layout").is_err());
        convert(&mut d, "Layout");
        let e = save_all(&mut d, &mut s).unwrap_err();
        assert!(e.to_string().contains("lien symbolique refusé"), "{e}");
        let meta = std::fs::symlink_metadata(layers.join("Layout.luau")).unwrap();
        assert!(meta.file_type().is_symlink());
        assert_eq!(read(&layers, "communs/Layout.luau"), "return {}\n");
        assert!(!layers.join("Layout.luau.bak").exists());
        assert!(!layers.join("Layout.toml").exists());
    }

    /// Keeping a generator aside never reads, creates or removes anything
    /// through a link out of the profile: neither when `layers` itself is
    /// one, nor when the generator taken over by another generated layer is.
    #[test]
    fn keeping_aside_stays_in_the_profile() {
        use std::os::unix::fs::symlink;
        let listing = |dir: &Path| {
            let mut v: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            v.sort();
            v
        };
        // `layers` is a link out.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("Layout.luau"), "return {}\n").unwrap();
        let tmp = tempfile::tempdir().unwrap();
        symlink(outside.path(), tmp.path().join("layers")).unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        assert!(d.profile.layers["Layout"].generated);
        let before = listing(outside.path());
        convert(&mut d, "Layout");
        let e = d.save(&HashMap::new()).unwrap_err();
        assert!(e.to_string().contains("lien symbolique refusé"), "{e}");
        assert_eq!(listing(outside.path()), before);

        // The generator is a link out, and a new generated layer took its
        // name.
        let secret = outside.path().join("secret.luau");
        std::fs::write(&secret, "-- hors profil\n").unwrap();
        let (tmp, _) = doc();
        symlink(&secret, tmp.path().join("layers/Layout.luau")).unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        convert(&mut d, "Layout");
        d.rename_layer("Layout", "Archive", &LayerParams::new())
            .unwrap();
        d.edit("", |p| {
            p.add_layer("Layout").unwrap();
            p.layers.get_mut("Layout").unwrap().generated = true;
        });
        let before = listing(&tmp.path().join("layers"));
        let e = d.save(&HashMap::new()).unwrap_err();
        assert!(e.to_string().contains("lien symbolique refusé"), "{e}");
        assert_eq!(listing(&tmp.path().join("layers")), before);
        assert_eq!(read(outside.path(), "secret.luau"), "-- hors profil\n");
    }

    /// A rename alone is reported, not « profil à jour ».
    #[test]
    fn save_summary_counts_renamed_layers() {
        // Referred to by nothing: only its file changes.
        let (tmp, _) = doc();
        std::fs::write(tmp.path().join("layers/Dev.toml"), "# dev\n").unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        d.rename_layer("Dev", "Outils", &LayerParams::new())
            .unwrap();
        assert_eq!(d.save(&HashMap::new()).unwrap(), "1 calque(s) renommé(s)");
        assert!(tmp.path().join("layers/Outils.toml").exists());

        // In the stack and edited: `deck.toml` and the layer are written too.
        let (_t, mut d) = doc();
        d.rename_layer("Main", "Principal", &LayerParams::new())
            .unwrap();
        d.edit("", |p| {
            p.layers
                .get_mut("Principal")
                .unwrap()
                .buttons
                .insert(Pos::new(0, 1), Button::default());
        });
        assert_eq!(
            d.save(&HashMap::new()).unwrap(),
            "2 fichier(s) enregistré(s), 1 calque(s) renommé(s)"
        );
    }

    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    }

    fn chmod(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// An autosave never writes the draft of a generator: a conversion keeps
    /// the generator as saved aside, and its undo writes it back as it was,
    /// permissions included, whatever the umask. The draft stays in the
    /// editor, unsaved, until Ctrl+S.
    #[test]
    fn autosaved_conversion_keeps_the_saved_generator_and_the_draft() {
        let (tmp, mut d) = generated_layout("-- disque\nreturn {}\n");
        let script = tmp.path().join("layers/Layout.luau");
        chmod(&script, 0o751);
        let mut s = Scripts::default();
        s.open(&d.profile, "layers/Layout").unwrap();
        s.set_text("layers/Layout", "-- brouillon\n");
        convert(&mut d, "Layout");
        wait_autosave(&mut d).unwrap().unwrap();
        assert!(!script.exists());
        assert_eq!(
            read(tmp.path(), "layers/Layout.luau.bak"),
            "-- disque\nreturn {}\n"
        );
        d.undo();
        wait_autosave(&mut d).unwrap().unwrap();
        assert_eq!(
            read(tmp.path(), "layers/Layout.luau"),
            "-- disque\nreturn {}\n"
        );
        assert_eq!(mode(&script), 0o751);
        assert!(d.take_restored() && !d.take_restored());
        assert!(s.is_dirty());
        assert_eq!(s.generator_texts()["Layout"], "-- brouillon\n");
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    /// A layer file comes back with its own permissions, not those the umask
    /// leaves to a new file.
    #[test]
    fn restored_layer_file_keeps_its_permissions() {
        let (tmp, mut d) = doc();
        let main = tmp.path().join("layers/Main.toml");
        chmod(&main, 0o666);
        d.edit("", |p| {
            p.remove_layer("Main");
        });
        d.save(&HashMap::new()).unwrap();
        d.undo();
        d.save(&HashMap::new()).unwrap();
        assert_eq!(mode(&main), 0o666);
        assert!(read(tmp.path(), "layers/Main.toml").starts_with("# calque principal"));
    }

    /// A name taken by another layer meanwhile: undoing back to the first one
    /// in one save sets the second one's file aside and gives the first one
    /// its own; redoing gives each its file again.
    #[test]
    fn name_reused_by_another_layer_gives_back_each_file() {
        let (tmp, mut d) = doc();
        d.edit("", |p| {
            p.remove_layer("Main");
        });
        d.save(&HashMap::new()).unwrap();
        d.edit("", |p| {
            p.add_layer("Main").unwrap();
            p.layers.get_mut("Main").unwrap().background = Some(deckoder_model::Color::WHITE);
        });
        d.save(&HashMap::new()).unwrap();
        let second = read(tmp.path(), "layers/Main.toml");
        assert!(!second.contains("calque principal"));
        d.undo();
        d.undo();
        d.save(&HashMap::new()).unwrap();
        assert!(read(tmp.path(), "layers/Main.toml").starts_with("# calque principal"));
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
        d.redo();
        d.redo();
        d.save(&HashMap::new()).unwrap();
        assert_eq!(read(tmp.path(), "layers/Main.toml"), second);
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    /// A layer file that is a symbolic link is taken out as a link, never
    /// through it, and comes back as the same link.
    #[test]
    fn deleted_linked_layer_comes_back_as_a_link() {
        let (tmp, _) = doc();
        let shared = tmp.path().join("partagé.toml");
        std::fs::rename(tmp.path().join("layers/Main.toml"), &shared).unwrap();
        let main = tmp.path().join("layers/Main.toml");
        std::os::unix::fs::symlink("../partagé.toml", &main).unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        let text = std::fs::read_to_string(&shared).unwrap();
        d.edit("", |p| {
            p.remove_layer("Main");
        });
        d.save(&HashMap::new()).unwrap();
        assert!(std::fs::symlink_metadata(&main).is_err());
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), text);
        d.undo();
        d.save(&HashMap::new()).unwrap();
        assert_eq!(
            std::fs::read_link(&main).unwrap(),
            Path::new("../partagé.toml")
        );
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), text);
    }

    /// A generator deleted elsewhere and lost by a reload comes back when the
    /// reload is undone, from what the editor knew of it.
    #[test]
    fn undoing_a_reload_brings_back_a_lost_generator() {
        let (tmp, mut d) = generated_layout("-- disque\nreturn {}\n");
        let known = crate::disk::Snapshot::scan(tmp.path());
        std::fs::remove_file(tmp.path().join("layers/Layout.luau")).unwrap();
        d.reload(Profile::load(tmp.path()).unwrap(), known.generators());
        assert!(!d.profile.layers.contains_key("Layout"));
        d.undo();
        d.save(&HashMap::new()).unwrap();
        assert_eq!(
            read(tmp.path(), "layers/Layout.luau"),
            "-- disque\nreturn {}\n"
        );
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    /// Reloads count in the undo limit, and the files kept for layers no
    /// step can bring back are dropped.
    #[test]
    fn history_stays_bounded() {
        let (tmp, mut d) = doc();
        for i in 0..MAX_UNDO + 5 {
            let mut p = d.profile.clone();
            p.settings.stack = vec![format!("L{i}")];
            d.reload(p, &Generators::new());
        }
        assert_eq!(d.undo.len(), MAX_UNDO);
        drop(tmp);

        let (_tmp, mut d) = doc();
        d.edit("", |p| {
            p.remove_layer("Main");
        });
        d.save(&HashMap::new()).unwrap();
        assert_eq!(d.archived_files.len(), 1);
        for i in 0..MAX_UNDO {
            d.edit("", |p| p.settings.stack = vec![format!("L{i}")]);
        }
        d.save(&HashMap::new()).unwrap();
        assert!(d.archived_files.is_empty());
    }

    /// The user keeps their version over a change made on disk: the layers
    /// and settings concerned are written even if the document did not
    /// change them.
    #[test]
    fn forced_files_are_written_over_the_disk() {
        let (tmp, mut d) = doc();
        std::fs::write(tmp.path().join("layers/Main.toml"), "fill = []\n").unwrap();
        std::fs::write(tmp.path().join("deck.toml"), "stack = []\n").unwrap();
        assert!(!d.is_dirty());
        d.force([("Main".to_owned(), None)], Some(None));
        assert!(d.is_dirty());
        wait_autosave(&mut d).unwrap().unwrap();
        assert!(!d.is_dirty());
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    /// Two layers of the same name and the same contents are still two
    /// files: undoing back to the first gives it its own, comments included;
    /// so does replacing a layer before its deletion was ever written.
    #[test]
    fn identity_decides_the_file_not_the_contents() {
        let (tmp, _) = doc();
        std::fs::write(tmp.path().join("layers/Main.toml"), "# premier\n").unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        d.edit("", |p| {
            p.remove_layer("Main");
        });
        d.save(&HashMap::new()).unwrap();
        d.edit("", |p| p.add_layer("Main").unwrap());
        d.save(&HashMap::new()).unwrap();
        assert!(!read(tmp.path(), "layers/Main.toml").contains("premier"));
        d.undo();
        d.undo();
        d.save(&HashMap::new()).unwrap();
        assert_eq!(read(tmp.path(), "layers/Main.toml"), "# premier\n");

        // Deleted and made again in one save.
        let (tmp, mut d) = doc();
        d.edit("", |p| {
            p.remove_layer("Main");
        });
        d.edit("", |p| p.add_layer("Main").unwrap());
        d.save(&HashMap::new()).unwrap();
        assert!(read(tmp.path(), "layers/Main.toml.bak").starts_with("# calque principal"));
        d.undo();
        d.undo();
        d.save(&HashMap::new()).unwrap();
        assert!(read(tmp.path(), "layers/Main.toml").starts_with("# calque principal"));
    }

    /// Each state left by a reload comes back with the generator it had then:
    /// a conversion not written yet, or a revision changed and reverted
    /// elsewhere before the generator was deleted.
    #[test]
    fn states_left_by_a_reload_keep_their_generator_revision() {
        let (tmp, mut d) = generated_layout("-- un\nreturn {}\n");
        let script = tmp.path().join("layers/Layout.luau");
        // Converted here, deleted elsewhere before the conversion was written.
        convert(&mut d, "Layout");
        let known = crate::disk::Snapshot::scan(tmp.path());
        std::fs::remove_file(&script).unwrap();
        d.reload(Profile::load(tmp.path()).unwrap(), known.generators());
        d.undo();
        d.undo();
        d.save(&HashMap::new()).unwrap();
        assert_eq!(read(tmp.path(), "layers/Layout.luau"), "-- un\nreturn {}\n");

        // Changed elsewhere (read), then deleted elsewhere (read again): each
        // undo writes back the revision of its state.
        let (tmp, mut d) = generated_layout("-- un\nreturn {}\n");
        let script = tmp.path().join("layers/Layout.luau");
        d.edit("", |p| p.settings.stack.clear());
        d.save(&HashMap::new()).unwrap();
        let known = crate::disk::Snapshot::scan(tmp.path());
        std::fs::write(&script, "-- deux\nreturn {}\n").unwrap();
        let mut p = Profile::load(tmp.path()).unwrap();
        p.settings.stack = vec!["Main".into()];
        std::fs::write(tmp.path().join("deck.toml"), "stack = [\"Main\"]\n").unwrap();
        d.reload(p, known.generators());
        let known = crate::disk::Snapshot::scan(tmp.path());
        std::fs::remove_file(&script).unwrap();
        d.reload(Profile::load(tmp.path()).unwrap(), known.generators());
        d.undo();
        d.save(&HashMap::new()).unwrap();
        assert_eq!(
            read(tmp.path(), "layers/Layout.luau"),
            "-- deux\nreturn {}\n"
        );
    }

    /// A link comes back as a link, never replaced by a copy of what the
    /// layer was: the layer is what its target holds now.
    #[test]
    fn restored_link_follows_its_target() {
        let (tmp, _) = doc();
        let shared = tmp.path().join("partagé.toml");
        std::fs::rename(tmp.path().join("layers/Main.toml"), &shared).unwrap();
        let main = tmp.path().join("layers/Main.toml");
        std::os::unix::fs::symlink("../partagé.toml", &main).unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        d.edit("", |p| {
            p.remove_layer("Main");
        });
        d.save(&HashMap::new()).unwrap();
        std::fs::write(&shared, "fill = [\"2,2\"]\n").unwrap();
        d.undo();
        d.save(&HashMap::new()).unwrap();
        assert!(std::fs::symlink_metadata(&main).unwrap().is_symlink());
        assert_eq!(
            std::fs::read_to_string(&shared).unwrap(),
            "fill = [\"2,2\"]\n"
        );
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }

    /// A layers/ directory that is a link: no layer file is removed or made
    /// through it.
    #[test]
    fn linked_layers_directory_is_not_written_through() {
        let (tmp, _) = doc();
        let outside = tempfile::tempdir().unwrap();
        std::fs::rename(tmp.path().join("layers"), outside.path().join("layers")).unwrap();
        std::fs::write(outside.path().join("cible.toml"), "fill = []\n").unwrap();
        std::fs::remove_file(outside.path().join("layers/Main.toml")).unwrap();
        std::os::unix::fs::symlink("../cible.toml", outside.path().join("layers/Main.toml"))
            .unwrap();
        std::os::unix::fs::symlink(outside.path().join("layers"), tmp.path().join("layers"))
            .unwrap();
        let mut d = Document::load(tmp.path()).unwrap();
        d.edit("", |p| {
            p.remove_layer("Main");
        });
        assert!(d.save(&HashMap::new()).is_err());
        assert!(std::fs::symlink_metadata(outside.path().join("layers/Main.toml")).is_ok());
    }

    /// The unsaved text of a converted generator is kept aside with the
    /// generator's permissions, and undoing gives the generator back with
    /// them even when Ctrl+S follows at once.
    #[test]
    fn generator_permissions_survive_ctrl_s() {
        let (tmp, mut d) = generated_layout("-- disque\nreturn {}\n");
        let script = tmp.path().join("layers/Layout.luau");
        chmod(&script, 0o600);
        let mut s = Scripts::default();
        s.open(&d.profile, "layers/Layout").unwrap();
        s.set_text("layers/Layout", "-- brouillon\n");
        convert(&mut d, "Layout");
        wait_autosave(&mut d).unwrap().unwrap();
        save_all(&mut d, &mut s).unwrap();
        assert_eq!(mode(&tmp.path().join("layers/Layout.luau.bak.1")), 0o600);
        d.undo();
        save_all(&mut d, &mut s).unwrap();
        assert_eq!(mode(&script), 0o600);
    }

    /// Generators kept aside for identities nothing can bring back are freed
    /// too.
    #[test]
    fn unreachable_generators_are_freed() {
        let (_tmp, mut d) = generated_layout("return {}\n");
        d.edit("", |p| {
            p.remove_layer("Layout");
        });
        d.save(&HashMap::new()).unwrap();
        assert!(!d.archived.is_empty());
        for i in 0..MAX_UNDO {
            d.edit("", |p| p.settings.stack = vec![format!("L{i}")]);
        }
        assert!(d.archived.is_empty());
    }

    /// A change made elsewhere to a renamed layer reaches the states where it
    /// still had its old name: undoing the rename keeps it.
    #[test]
    fn merged_change_follows_a_renamed_layer() {
        let (tmp, mut d) = doc();
        d.rename_layer("Main", "Nouveau", &LayerParams::new())
            .unwrap();
        d.save(&HashMap::new()).unwrap();
        d.edit("", |p| p.settings.stack.clear());
        std::fs::write(tmp.path().join("layers/Nouveau.toml"), "fill = [\"2,2\"]\n").unwrap();
        let disk = Profile::load(tmp.path()).unwrap();
        d.merge_disk(&disk, &BTreeSet::from(["Nouveau".to_owned()]), false);
        d.undo();
        d.undo();
        d.save(&HashMap::new()).unwrap();
        let p = Profile::load(tmp.path()).unwrap();
        assert_eq!(p.layers["Main"].fill, disk.layers["Nouveau"].fill);
        assert_eq!(p, d.profile);
    }

    /// A written layer deleted and a generated one created under its name
    /// before the deletion is written: one file each, the profile reads.
    #[test]
    fn generated_layer_adopted_over_a_deleted_written_one() {
        let (tmp, mut d) = doc();
        d.edit("", |p| {
            p.remove_layer("Main");
        });
        std::fs::write(tmp.path().join("layers/Main.luau"), LAYER_TEMPLATE).unwrap();
        d.edit("", |p| {
            p.add_layer("Main").unwrap();
            p.layers.get_mut("Main").unwrap().generated = true;
        });
        d.adopt_generated("Main");
        d.save(&HashMap::new()).unwrap();
        assert!(!tmp.path().join("layers/Main.toml").exists());
        assert_eq!(Profile::load(tmp.path()).unwrap(), d.profile);
    }
}
