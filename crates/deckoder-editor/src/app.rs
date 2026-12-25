//! The editor window.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use deckoder_engine::{Engine, Grid, Network, favicon};
use deckoder_i18n::{Message, msg, tr};
use deckoder_ipc::Request;
use deckoder_model::{Button, Color, FocusedApp, LayerOp, Pos, Profile};
use deckoder_platform::RecordingPlatform;
use egui::{
    Align2, Color32, FontId, Key, KeyboardShortcut, Modifiers, Rect, RichText, Sense, Stroke,
    StrokeKind, TextureHandle, TextureOptions, Ui, Vec2, pos2, vec2,
};
use notify::{RecursiveMode, Watcher};

use crate::code::{self, CodeAction, ScriptUi, Scripts};
use crate::disk::{Changed, Snapshot, classify};
use crate::doc::{self, Document, LayerParams};
use crate::drop::{Dropped, interpret};
use crate::language;
use crate::live::Live;
use crate::widgets::{self, Context as WContext, TextMenu};

/// Size keys are rendered at in the editor; the device uses its own size.
const PREVIEW_KEY_SIZE: u32 = 144;
pub const ACCENT: Color32 = Color32::from_rgb(90, 150, 255);
const SELECTED: Color32 = Color32::from_rgb(255, 196, 60);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Edit,
    Test,
}

enum Dialog {
    NewLayer {
        name: String,
        error: Option<String>,
        /// Made by a script rather than written.
        generated: bool,
    },
    RenameLayer {
        old: String,
        new: String,
        error: Option<String>,
    },
    DeleteLayer {
        name: String,
        refs: Vec<String>,
    },
    NewGroup {
        name: String,
    },
    NewScript {
        name: String,
        error: Option<String>,
        /// The button that gets the script.
        target: Option<(String, Pos)>,
    },
    /// Unsaved changes: save, discard or cancel before going on.
    Unsaved(Pending),
}

/// What replaces the document, once its unsaved changes are dealt with.
enum Pending {
    Quit,
    Reload,
    Open(PathBuf),
}

/// What a click or a menu asked for, applied once the grid is drawn.
enum CellAction {
    Select(Pos),
    Create(Pos),
    Delete(Pos),
    Copy(Pos),
    Cut(Pos),
    Paste(Pos),
    ToggleFill(Pos),
    FillRow(u8, bool),
    Move(Pos, Pos),
    Press(Pos),
    Release(Pos),
}

struct Status {
    /// Kept untranslated: drawn in the language of the moment.
    message: Message,
    error: bool,
}

pub struct EditorApp {
    doc: Document,
    /// Set when the profile on disk cannot be read: editing is blocked.
    blocked: Option<String>,
    dir: PathBuf,
    engine: Engine,
    recorder: Arc<RecordingPlatform>,
    /// Where the preview keeps the icons of web sites.
    favicon_dir: Option<PathBuf>,
    grid: Grid,
    textures: Vec<Option<TextureHandle>>,
    mode: Mode,
    edit_layer: Option<String>,
    selected: Option<Pos>,
    drag_from: Option<Pos>,
    clipboard: Option<Button>,
    dialog: Option<Dialog>,
    status: Status,
    live: Live,
    live_stack_version: u64,
    fs_rx: Receiver<notify::Result<notify::Event>>,
    _watcher: Option<notify::RecommendedWatcher>,
    /// The directory the watch is on (device, inode): replaced under the
    /// same name, it is watched anew.
    watched: Option<(u64, u64)>,
    /// The files of the profile as the editor last read or wrote them.
    known: Snapshot,
    /// A change made elsewhere waits for the user's choice (banner); the
    /// files concerned.
    disk_changed: bool,
    conflicts: Vec<PathBuf>,
    /// Files the user kept their version of, not written yet: in conflict
    /// until they are.
    kept_mine: BTreeSet<PathBuf>,
    /// The last write of the profile failed; autosave keeps trying.
    save_failed: bool,
    quit_confirmed: bool,
    scripts: Scripts,
    /// Name typed for a new script parameter.
    new_param: String,
    /// Key held down in test mode.
    pressed: Option<Pos>,
}

impl EditorApp {
    pub fn new(cc: &eframe::CreationContext, dir: PathBuf, rows: u8, cols: u8) -> Self {
        Self::build(
            Live::start(cc.egui_ctx.clone()),
            favicon::cache_dir(),
            dir,
            rows,
            cols,
        )
    }

    fn build(live: Live, favicon_dir: Option<PathBuf>, dir: PathBuf, rows: u8, cols: u8) -> Self {
        let grid = Grid {
            rows,
            cols,
            key_size: PREVIEW_KEY_SIZE,
        };
        let (doc, blocked) = match open_document(&dir) {
            Ok(doc) => (doc, None),
            Err(e) => (Document::new(empty_profile(&dir)), Some(e)),
        };
        let (engine, recorder) = preview_engine(&doc.profile, grid, favicon_dir.clone());
        let (fs_tx, fs_rx) = channel();
        let watcher = watch(&dir, fs_tx);
        let mut app = Self {
            doc,
            blocked,
            dir,
            engine,
            recorder,
            favicon_dir,
            grid,
            textures: vec![None; grid.key_count()],
            mode: Mode::Edit,
            edit_layer: None,
            selected: None,
            drag_from: None,
            clipboard: None,
            dialog: None,
            status: Status {
                message: Message::Text(String::new()),
                error: false,
            },
            live,
            live_stack_version: 0,
            fs_rx,
            _watcher: watcher,
            watched: None,
            known: Snapshot::default(),
            disk_changed: false,
            conflicts: Vec::new(),
            kept_mine: BTreeSet::new(),
            save_failed: false,
            quit_confirmed: false,
            scripts: Scripts::default(),
            new_param: String::new(),
            pressed: None,
        };
        app.known = Snapshot::scan(&app.dir);
        app.watched = dir_id(&app.dir);
        app.pick_edit_layer();
        if !app.dir.exists() {
            app.info(msg!("status.new_profile", dir = app.dir.display()));
        }
        app
    }

    fn info(&mut self, message: impl Into<Message>) {
        self.status = Status {
            message: message.into(),
            error: false,
        };
    }

    fn error(&mut self, message: impl Into<Message>) {
        self.status = Status {
            message: message.into(),
            error: true,
        };
    }

    fn layer_names(&self) -> Vec<String> {
        self.doc.profile.layers.keys().cloned().collect()
    }

    /// Keeps the edited layer valid; picks the top start-up layer otherwise.
    fn pick_edit_layer(&mut self) {
        let p = &self.doc.profile;
        if self
            .edit_layer
            .as_ref()
            .is_some_and(|l| p.layers.contains_key(l))
        {
            return;
        }
        self.edit_layer = p
            .settings
            .stack
            .iter()
            .rev()
            .find(|n| p.layers.contains_key(*n))
            .or_else(|| p.layers.keys().next())
            .cloned();
        self.show_edit_layer();
    }

    fn show_edit_layer(&mut self) {
        if let Some(l) = self.edit_layer.clone() {
            self.sync_engine();
            self.engine.layer_op(LayerOp::Show, &l);
        }
    }

    fn sync_engine(&mut self) {
        if !self.engine.uses_profile(&self.doc.profile) {
            self.engine.set_profile(self.doc.profile.clone());
        }
    }

    /// A layer as the deck shows it: a generated layer's content comes from the
    /// engine, which runs its script.
    fn layer_view(&self, name: &str) -> Option<&deckoder_model::Layer> {
        let l = self.doc.profile.layers.get(name)?;
        if l.generated {
            self.engine.profile().layers.get(name)
        } else {
            Some(l)
        }
    }

    fn is_generated(&self, name: &str) -> bool {
        self.doc
            .profile
            .layers
            .get(name)
            .is_some_and(|l| l.generated)
    }

    /// Replaces a generated layer by a written copy of what it shows now. Saving
    /// writes `layers/<name>.toml` and keeps the script aside as
    /// `<name>.luau.bak` (`.bak.<n>` when that name is taken).
    fn convert_layer(&mut self, name: &str) {
        let Some(mut layer) = self.engine.profile().layers.get(name).cloned() else {
            return;
        };
        layer.generated = false;
        let n = name.to_owned();
        self.edit(&format!("convert {name}"), |p| {
            p.layers.insert(n, layer);
        });
        self.info(msg!("status.layer_converted", name = name));
    }

    fn edit(&mut self, key: &str, f: impl FnOnce(&mut Profile)) {
        if self.blocked.is_some() {
            return;
        }
        self.doc.edit(key, f);
    }

    fn edit_layer_mut(&mut self, key: &str, f: impl FnOnce(&mut deckoder_model::Layer)) {
        let Some(name) = self.edit_layer.clone() else {
            return;
        };
        if self.is_generated(&name) {
            self.info(msg!("status.layer_generated", name = name));
            return;
        }
        self.edit(key, |p| {
            if let Some(l) = p.layers.get_mut(&name) {
                f(l);
            }
        });
    }

    /// Shows a script in the code panel; a name that is not a simple file name
    /// of the profile is refused.
    fn open_script(&mut self, name: &str) {
        if let Err(e) = self.scripts.open(&self.doc.profile, name) {
            self.error(e);
        }
    }

    /// The profile as the deck shows it: generated layers hold the buttons
    /// their script makes.
    fn view_profile(&mut self) -> Profile {
        self.sync_engine();
        let mut p = self.doc.profile.clone();
        for (name, l) in p.layers.iter_mut().filter(|(_, l)| l.generated) {
            if let Some(g) = self.engine.profile().layers.get(name) {
                *l = g.clone();
                l.generated = true;
            }
        }
        p
    }

    /// The parameters of kind `layer` declared by the scripts of the buttons
    /// of `view`, with their defaults.
    fn layer_params(&mut self, view: &Profile) -> LayerParams {
        let scripts: std::collections::BTreeSet<String> = view
            .layers
            .values()
            .flat_map(|l| l.buttons.values())
            .filter_map(|b| b.script.clone())
            .collect();
        scripts
            .into_iter()
            .filter_map(|s| {
                let t = self.scripts.button_type(&self.doc.profile, &s)?;
                let params: Vec<doc::LayerParam> = t
                    .params
                    .iter()
                    .filter(|p| p.kind == deckoder_script::ParamKind::Layer)
                    .map(|p| doc::LayerParam {
                        name: p.name.clone(),
                        default: p
                            .default
                            .as_ref()
                            .and_then(toml::Value::as_str)
                            .map(str::to_owned),
                    })
                    .collect();
                (!params.is_empty()).then_some((s, params))
            })
            .collect()
    }

    /// The layers whose buttons refer to `name`, generated ones included.
    fn layers_referring_to(&mut self, name: &str) -> Vec<String> {
        let view = self.view_profile();
        let params = self.layer_params(&view);
        doc::layers_referring_to(&view, name, &params)
    }

    /// Renames a layer and the references to it, then shows it. Generated
    /// layers and the defaults of the scripts keep the old name: the status
    /// bar says which.
    fn rename_layer(&mut self, old: &str, new: &str) -> Result<(), String> {
        let view = self.view_profile();
        let params = self.layer_params(&view);
        let generated: Vec<String> = doc::layers_referring_to(&view, old, &params)
            .into_iter()
            .filter(|l| self.is_generated(l))
            .collect();
        let defaults: std::collections::BTreeSet<&String> = params
            .iter()
            .filter(|(_, ps)| ps.iter().any(|p| p.default.as_deref() == Some(old)))
            .map(|(s, _)| s)
            .collect();
        self.doc
            .rename_layer(old, new, &params)
            .map_err(|e| e.to_string())?;
        self.edit_layer = Some(new.to_owned());
        self.show_edit_layer();
        let list = |names: Vec<&String>| {
            let quoted = names
                .iter()
                .map(|n| msg!("common.quoted", name = n))
                .collect();
            Message::join(quoted, ", ".into())
        };
        let mut notes = Vec::new();
        if !generated.is_empty() {
            notes.push(msg!(
                "status.rename_generated_refs",
                layers = list(generated.iter().collect()),
                old = old
            ));
        }
        if !defaults.is_empty() {
            notes.push(msg!(
                "status.rename_script_defaults",
                scripts = list(defaults.into_iter().collect()),
                old = old,
                new = new
            ));
        }
        let note = |notes| Message::join(notes, msg!("common.note_separator"));
        if !generated.is_empty() {
            self.error(note(notes));
        } else if !notes.is_empty() {
            self.info(note(notes));
        }
        Ok(())
    }

    /// Changes not on disk: a profile change waiting for its autosave, or the
    /// text of a script (saved by hand only).
    fn is_dirty(&self) -> bool {
        self.doc.is_dirty() || self.scripts.is_dirty()
    }

    /// Ctrl+S: writes the profile now, and the scripts. With the banner up,
    /// the user keeps their version of the files changed elsewhere.
    fn save(&mut self) {
        if self.blocked.is_some() {
            return;
        }
        if self.disk_changed {
            if !self.keep_mine() {
                return;
            }
        } else if !self.check_disk() {
            self.error(msg!("status.disk_changed_save"));
            return;
        }
        let result = doc::save_all(&mut self.doc, &mut self.scripts);
        self.after_write();
        match result {
            Ok(msg) => {
                self.save_failed = false;
                self.info(msg);
            }
            // The profile is written first: still dirty, it failed; clean,
            // a script did.
            Err(e) if self.doc.is_dirty() => self.save_failed(e),
            Err(e) => self.error(msg!("status.script_save_failed", error = e)),
        }
    }

    /// Writes the profile once its last change has settled. Undo and redo are
    /// changes too: going back in the history goes back on disk. Scripts are
    /// left to Ctrl+S: the unsaved text of a generator stays in its buffer,
    /// and what a conversion keeps aside is the generator as saved.
    fn autosave(&mut self, ctx: &egui::Context) {
        // A change from outside waits for the user's choice (banner).
        if self.blocked.is_some() || self.disk_changed {
            return;
        }
        match self.doc.autosave_in() {
            None => return,
            Some(left) if left > Duration::ZERO => {
                ctx.request_repaint_after(left);
                return;
            }
            Some(_) => {}
        }
        if !self.check_disk() {
            return;
        }
        let result = self.doc.autosave(&HashMap::new());
        if result.is_some() {
            self.after_write();
        }
        match result {
            None => {}
            Some(Ok(_)) => {
                if self.save_failed {
                    self.info(msg!("status.profile_saved"));
                }
                self.save_failed = false;
            }
            Some(Err(e)) => {
                self.save_failed(e);
                if let Some(left) = self.doc.autosave_in() {
                    ctx.request_repaint_after(left);
                }
            }
        }
    }

    /// Writes a pending profile change at once (quitting, opening another
    /// profile). False if it could not be written, or if the profile changed
    /// on disk meanwhile.
    fn flush(&mut self) -> bool {
        // A new profile nobody changed is not written.
        if self.blocked.is_some() || self.doc.autosave_in().is_none() {
            return true;
        }
        if self.disk_changed || !self.check_disk() {
            self.error(msg!("status.disk_changed_choose"));
            return false;
        }
        let result = self.doc.save(&HashMap::new());
        self.after_write();
        match result {
            Ok(_) => {
                self.save_failed = false;
                true
            }
            Err(e) => {
                self.save_failed(e);
                false
            }
        }
    }

    /// After the editor wrote in the profile (even partly): the files it
    /// wrote are known as they are now, and the preview reads the scripts
    /// again when generators came back or files came and went (a generator
    /// may list the profile).
    fn after_write(&mut self) {
        let mut paths = self.doc.take_touched();
        paths.extend(self.scripts.take_written());
        let listed = self.known.learn(&self.dir, &paths);
        if self.doc.take_restored() | listed {
            self.engine.reload(self.doc.profile.clone());
        }
        // A new profile: its directory exists now; or another directory
        // took its place.
        if self._watcher.is_none() || self.watched != dir_id(&self.dir) {
            self.rewatch();
        }
    }

    fn save_failed(&mut self, e: std::io::Error) {
        self.save_failed = true;
        self.error(msg!("status.save_failed", error = e));
    }

    /// The changed paths `diff` that a write of the editor is about to
    /// replace, move or remove: a layer or the settings the next save
    /// writes, a script with unsaved text, a file the user kept their
    /// version of.
    fn conflicts_in(&self, diff: &[PathBuf]) -> Vec<PathBuf> {
        let layers = self.doc.pending_layers();
        let settings = self.doc.settings_pending();
        let dirty = self.scripts.dirty_names();
        diff.iter()
            .filter(|p| {
                self.kept_mine.contains(*p)
                    || match classify(p) {
                        Changed::Settings => settings,
                        Changed::Layer(n) => layers.contains(n),
                        Changed::Generator(l) => {
                            layers.contains(l) || dirty.contains(&code::layer_script(l))
                        }
                        Changed::Script(n) => dirty.iter().any(|d| d == n),
                        Changed::Other => false,
                    }
            })
            .cloned()
            .collect()
    }

    fn show_conflicts(&mut self, conflicts: Vec<PathBuf>) {
        self.disk_changed = true;
        self.conflicts = conflicts;
    }

    fn clear_conflicts(&mut self) {
        self.disk_changed = false;
        self.conflicts.clear();
    }

    /// Compares the disk with what the editor knows of it. A change to a file
    /// the editor is about to write: false, and the banner asks which version
    /// to keep. Any other change is taken at once (true): the profile read
    /// again if nothing is pending, else only the files that changed merged
    /// into it; scripts without unsaved text follow too.
    /// Watches the profile directory as it is now.
    fn rewatch(&mut self) {
        let (tx, rx) = channel();
        self._watcher = watch(&self.dir, tx);
        self.fs_rx = rx;
        self.watched = dir_id(&self.dir);
    }

    fn check_disk(&mut self) -> bool {
        // Another directory under the same name: the watch follows it, even
        // when nothing differs in it.
        if self._watcher.is_some() && self.dir.exists() && self.watched != dir_id(&self.dir) {
            self.rewatch();
        }
        let now = Snapshot::scan(&self.dir);
        let diff = self.known.diff(&now);
        if diff.is_empty() {
            // Back to what the editor knows: nothing left to choose.
            if self.kept_mine.is_empty() {
                self.clear_conflicts();
            }
            return self.kept_mine.is_empty();
        }
        // The directory of an open profile gone: nothing to merge, the
        // document and its history stay until the user chooses.
        if !self.dir.exists() && !self.doc.is_new() {
            // Watching where the directory went: watched again once it is
            // made anew (after_write).
            self._watcher = None;
            self.watched = None;
            self.show_conflicts(diff);
            self.error(msg!("status.dir_gone", dir = self.dir.display()));
            return false;
        }
        // The profile did not read: the document is a stand-in, replaced
        // whole by the profile once it reads.
        if self.blocked.is_some() {
            match open_document(&self.dir) {
                Ok(d) => {
                    self.doc = d;
                    self.scripts.discard_changes(&self.doc.profile);
                    self.engine.reload(self.doc.profile.clone());
                    self.after_reload();
                    self.info(msg!("status.repaired"));
                    return true;
                }
                Err(e) => {
                    self.blocked = Some(e);
                    self.known = now;
                    return false;
                }
            }
        }
        let conflicts = self.conflicts_in(&diff);
        if !conflicts.is_empty() {
            self.show_conflicts(conflicts);
            return false;
        }
        let mut layers = BTreeSet::new();
        let mut settings = false;
        for p in &diff {
            match classify(p) {
                Changed::Settings => settings = true,
                Changed::Layer(n) | Changed::Generator(n) => {
                    layers.insert(n.to_owned());
                }
                Changed::Script(_) | Changed::Other => {}
            }
        }
        if settings || !layers.is_empty() {
            match Profile::load(&self.dir) {
                // Being edited by hand, maybe: autosave waits rather than
                // writing over it.
                Err(e) => {
                    self.show_conflicts(diff);
                    self.error(msg!("status.disk_unreadable", error = e));
                    return false;
                }
                Ok(disk) if self.doc.is_dirty() => {
                    self.doc.merge_disk(&disk, &layers, settings);
                    self.info(msg!("status.merged"));
                }
                Ok(disk) => {
                    self.doc.reload(disk, self.known.generators());
                    self.save_failed = false;
                    self.info(msg!("status.reloaded_changed"));
                }
            }
            self.blocked = None;
            self.pick_edit_layer();
        }
        self.scripts.refresh_from_disk(&self.doc.profile);
        self.engine.reload(self.doc.profile.clone());
        self.known = now;
        // Files the user kept their version of and that are not written
        // yet stay in the banner, which blocks writing until they are.
        if !self.kept_mine.is_empty() {
            self.show_conflicts(self.kept_mine.iter().cloned().collect());
            return false;
        }
        self.clear_conflicts();
        true
    }

    /// « Garder les miennes »: each file in conflict gets the editor's
    /// version: layers and settings from the document, written whole;
    /// generators as the editor last saw them; scripts with their unsaved
    /// text; a file the editor has no version of goes aside (`.bak`). Other
    /// changes on disk are taken as usual. Only what was written leaves the
    /// banner: a file that could not be stays in conflict. The list is
    /// checked again first: a file that changed since it was shown asks
    /// again.
    fn keep_mine(&mut self) -> bool {
        let now = Snapshot::scan(&self.dir);
        let pending = self.conflicts_in(&self.known.diff(&now));
        if pending.iter().any(|p| !self.conflicts.contains(p)) {
            let mut all = pending;
            all.extend(self.conflicts.iter().cloned());
            all.sort();
            all.dedup();
            self.show_conflicts(all);
            self.error(msg!("status.conflicts_grew"));
            return false;
        }
        let shown = std::mem::take(&mut self.conflicts);
        let dirty = self.scripts.dirty_names();
        let profile = self.doc.profile.clone();
        let mut failed: Vec<(PathBuf, String)> = Vec::new();
        let mut resolved = Vec::new();
        let mut by_save = Vec::new();
        let mut layers = Vec::new();
        let mut settings = None;
        let written = |n: &str, p: &Profile| p.layers.get(n).is_some_and(|l| !l.generated);
        let generated = |l: Option<&deckoder_model::Layer>| l.is_some_and(|l| l.generated);
        for path in &shown {
            let full = self.dir.join(path);
            let io = |r: std::io::Result<()>| r.map_err(|e| e.to_string());
            let done = match classify(path) {
                // Onto the text the editor last read: its comments and
                // unknown keys stay, nothing of the other version does.
                Changed::Settings => {
                    settings = Some(self.known.toml(path).map(str::to_owned));
                    by_save.push(path.clone());
                    continue;
                }
                Changed::Layer(n) if written(n, &profile) => {
                    layers.push((n.to_owned(), self.known.toml(path).map(str::to_owned)));
                    by_save.push(path.clone());
                    continue;
                }
                // Deleted or converted here: the save takes the file aside,
                // for an undo to bring back.
                Changed::Layer(n) if self.doc.saved_layer(n).is_some_and(|l| !l.generated) => {
                    by_save.push(path.clone());
                    continue;
                }
                Changed::Layer(_) => io(doc::put_aside(&self.dir, &full).map(drop)),
                // A generator only while its layer is generated: a draft
                // left by a conversion is no file of the profile.
                Changed::Generator(l)
                    if generated(profile.layers.get(l))
                        && dirty.contains(&code::layer_script(l)) =>
                {
                    self.scripts.save_one(&profile, &code::layer_script(l))
                }
                Changed::Generator(l) if generated(profile.layers.get(l)) => {
                    match self.known.generator(l) {
                        Some((text, mode)) => io(doc::replace_file(&self.dir, &full, text, *mode)),
                        None => Err(tr!("status.no_editor_version").to_owned()),
                    }
                }
                Changed::Generator(l) if generated(self.doc.saved_layer(l)) => {
                    by_save.push(path.clone());
                    continue;
                }
                Changed::Generator(_) => io(doc::put_aside(&self.dir, &full).map(drop)),
                Changed::Script(n) if dirty.iter().any(|d| d == n) => {
                    self.scripts.save_one(&profile, n)
                }
                // Nothing of the editor's: as on disk.
                _ => Ok(()),
            };
            match done {
                Ok(()) => {
                    self.kept_mine.remove(path);
                    resolved.push(path.clone());
                }
                Err(e) => {
                    // Still the user's choice: in conflict until written.
                    self.kept_mine.insert(path.clone());
                    failed.push((path.clone(), e));
                }
            }
        }
        self.known.learn(&self.dir, &resolved);
        self.kept_mine.extend(by_save.iter().cloned());
        self.doc.force(layers, settings);
        let saved = self.doc.save(&HashMap::new());
        self.after_write();
        // Errors of the profile as a whole: shown, never taken for files in
        // conflict (those are written over on the next choice).
        let mut diag: Vec<String> = Vec::new();
        match saved {
            Ok(_) => {
                for p in &by_save {
                    self.kept_mine.remove(p);
                }
            }
            Err(e) => {
                diag.push(format!("{} : {e}", self.dir.display()));
                self.save_failed(e);
            }
        }
        // Whatever else changed on disk, as usual; open scripts and the
        // preview follow what is there now (backups listed included).
        self.clear_conflicts();
        let rest = self.check_disk();
        self.scripts.refresh_from_disk(&self.doc.profile);
        self.engine.reload(self.doc.profile.clone());
        if let Err(e) = Profile::load(&self.dir) {
            diag.push(e.to_string());
        }
        if !failed.is_empty() || !diag.is_empty() {
            // Only files in conflict: those the user chose to keep.
            let mut all: Vec<PathBuf> = failed.iter().map(|(p, _)| p.clone()).collect();
            all.extend(self.kept_mine.iter().cloned());
            all.extend(self.conflicts.iter().cloned());
            all.sort();
            all.dedup();
            if !all.is_empty() {
                self.show_conflicts(all);
            }
            let why: Vec<String> = failed
                .iter()
                .map(|(p, e)| format!("{} : {e}", p.display()))
                .chain(diag)
                .collect();
            self.error(msg!("status.kept_not_written", files = why.join(" ; ")));
            return false;
        }
        if rest {
            self.save_failed = false;
            self.info(msg!("status.kept_written"));
        }
        rest
    }

    fn reload_from_disk(&mut self) {
        if !self.dir.exists() {
            // A new profile whose directory is still missing stays to be
            // written whole at the first change.
            if self.doc.is_new() {
                self.doc = Document::new(empty_profile(&self.dir));
                self.scripts.discard_changes(&self.doc.profile);
                self.after_reload();
                self.engine.reload(self.doc.profile.clone());
                self.info(msg!("status.new_profile", dir = self.dir.display()));
            } else {
                // Nothing to read: the profile and its history stay.
                self.error(msg!("status.dir_gone_reload", dir = self.dir.display()));
            }
            return;
        }
        match open_document(&self.dir) {
            Ok(d) => {
                // A stand-in for a profile that did not read is no state to
                // come back to: replaced, history and all.
                if self.blocked.is_some() {
                    self.doc = d;
                } else {
                    self.doc.reload(d.profile, self.known.generators());
                }
                self.scripts.discard_changes(&self.doc.profile);
                self.after_reload();
                self.engine.reload(self.doc.profile.clone());
                self.info(msg!("status.reloaded"));
            }
            Err(e) => self.error(e),
        }
    }

    fn after_reload(&mut self) {
        // Watched afresh: the directory may have been moved away and back,
        // or replaced, since the watch was set.
        self.rewatch();
        self.blocked = None;
        self.clear_conflicts();
        self.kept_mine.clear();
        self.save_failed = false;
        self.known = Snapshot::scan(&self.dir);
        self.pick_edit_layer();
    }

    /// Runs `then` at once when nothing is unsaved; otherwise asks first to
    /// save or discard the changes of the profile and of the scripts. A profile
    /// change waiting for its autosave is written first.
    fn guard(&mut self, then: Pending, ctx: &egui::Context) {
        let flushed = self.flush();
        if (!flushed || self.scripts.is_dirty()) && self.blocked.is_none() {
            self.dialog = Some(Dialog::Unsaved(then));
        } else {
            self.proceed(then, ctx);
        }
    }

    fn proceed(&mut self, then: Pending, ctx: &egui::Context) {
        match then {
            Pending::Quit => {
                self.quit_confirmed = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Pending::Reload => self.reload_from_disk(),
            Pending::Open(dir) => self.open_profile(dir),
        }
    }

    /// Another profile, with a preview of its own: nothing of the previous
    /// profile's scripts (key state, visibility, paused sequences) carries over.
    fn open_profile(&mut self, dir: PathBuf) {
        match open_document(&dir) {
            Ok(doc) => {
                self.doc = doc;
                self.scripts = Scripts::default();
                self.blocked = None;
                self.dir = dir;
                self.rewatch();
                (self.engine, self.recorder) =
                    preview_engine(&self.doc.profile, self.grid, self.favicon_dir.clone());
                self.textures = vec![None; self.grid.key_count()];
                self.edit_layer = None;
                self.selected = None;
                self.pressed = None;
                self.drag_from = None;
                self.after_reload();
                self.info(msg!("status.profile_opened", dir = self.dir.display()));
            }
            Err(e) => self.error(e),
        }
    }

    // ------------------------------------------------------------ per frame

    fn poll_files(&mut self) {
        let mut changed = false;
        while let Ok(ev) = self.fs_rx.try_recv() {
            if let Ok(ev) = ev
                && !ev.kind.is_access()
            {
                changed = true;
            }
        }
        if changed {
            self.check_disk();
        }
    }

    fn poll_live(&mut self) {
        let state = self.live.state();
        if self.mode == Mode::Test
            && state.stack_version != self.live_stack_version
            && let Some((order, visible)) = &state.stack
        {
            self.sync_engine();
            self.engine.restore_stack(order, visible);
        }
        self.live_stack_version = state.stack_version;
        // Keys that run an application's command show its icon: the commands
        // of the instance the daemon uses.
        let apps = state.app_per_name();
        for a in &apps {
            self.engine.set_app_commands(&a.app, a.commands.clone());
        }
        // In Test mode the preview knows what the focused application is doing,
        // as the deck does: its scripts read `app.context()`, its layers follow
        // the context. While editing, the layers stay where the user put them.
        let focused = (self.mode == Mode::Test)
            .then(|| apps.iter().find(|a| a.focused))
            .flatten()
            .map(|a| FocusedApp::new(&a.app, a.context.clone()));
        self.engine.set_focused_app(focused);
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        let cmd = |k| KeyboardShortcut::new(Modifiers::COMMAND, k);
        let cmd_shift = |k| KeyboardShortcut::new(Modifiers::COMMAND | Modifiers::SHIFT, k);
        if ctx.input_mut(|i| i.consume_shortcut(&cmd(Key::S))) {
            self.save();
        }
        // A text field (the code editor…) keeps Ctrl+Z for itself.
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        if ctx.input_mut(|i| {
            i.consume_shortcut(&cmd_shift(Key::Z)) || i.consume_shortcut(&cmd(Key::Y))
        }) {
            self.doc.redo();
        }
        if ctx.input_mut(|i| i.consume_shortcut(&cmd(Key::Z))) {
            self.doc.undo();
        }
        if self.mode != Mode::Edit {
            return;
        }
        let Some(pos) = self.selected else { return };
        let mut action = None;
        ctx.input_mut(|i| {
            if i.consume_shortcut(&cmd(Key::C)) {
                action = Some(CellAction::Copy(pos));
            } else if i.consume_shortcut(&cmd(Key::X)) {
                action = Some(CellAction::Cut(pos));
            } else if i.consume_shortcut(&cmd(Key::V)) {
                action = Some(CellAction::Paste(pos));
            } else if i.key_pressed(Key::Delete) {
                action = Some(CellAction::Delete(pos));
            } else if i.key_pressed(Key::Enter) {
                action = Some(CellAction::Create(pos));
            }
            let (dr, dc): (i32, i32) = if i.key_pressed(Key::ArrowLeft) {
                (0, -1)
            } else if i.key_pressed(Key::ArrowRight) {
                (0, 1)
            } else if i.key_pressed(Key::ArrowUp) {
                (-1, 0)
            } else if i.key_pressed(Key::ArrowDown) {
                (1, 0)
            } else {
                (0, 0)
            };
            if (dr, dc) != (0, 0) {
                let r = (pos.row as i32 + dr).clamp(0, self.grid.rows as i32 - 1);
                let c = (pos.col as i32 + dc).clamp(0, self.grid.cols as i32 - 1);
                action = Some(CellAction::Select(Pos::new(r as u8, c as u8)));
            }
        });
        if let Some(a) = action {
            self.apply(a);
        }
    }

    fn dropped_files(&mut self, ctx: &egui::Context, hovered: Option<Pos>) {
        let files: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if files.is_empty() || self.mode != Mode::Edit {
            return;
        }
        self.drop_files(files, hovered.or(self.selected));
    }

    /// Files dropped on the key `target` of the edited layer. Nothing is copied
    /// into the profile unless the layer can take it; several launchers fill
    /// the next free keys of the row, and those left without one are refused.
    fn drop_files(&mut self, files: Vec<PathBuf>, target: Option<Pos>) {
        let Some(mut pos) = target else {
            self.error(msg!("status.drop_on_key"));
            return;
        };
        let Some(layer) = self.edit_layer.clone() else {
            self.error(msg!("status.no_layer"));
            return;
        };
        if self.blocked.is_some() {
            return;
        }
        if self.is_generated(&layer) {
            self.error(msg!("status.layer_generated", name = layer));
            return;
        }
        let mut placed = 0;
        let mut refused = Vec::new();
        for file in files {
            // The key a launcher goes to: the target first, then the next free
            // keys of its row.
            let button_pos = if placed == 0 {
                Some(pos)
            } else {
                self.doc.profile.layers.get(&layer).and_then(|l| {
                    (pos.col + 1..self.grid.cols)
                        .map(|c| Pos::new(pos.row, c))
                        .find(|p| !l.buttons.contains_key(p))
                })
            };
            match interpret(&file, &self.dir) {
                Ok(Dropped::Icon(icon)) => {
                    self.edit_layer_mut("", |l| {
                        l.buttons.entry(pos).or_default().appearance.icon = Some(icon);
                    });
                    self.info(msg!(
                        "status.dropped_icon",
                        pos = pos,
                        file = file.display()
                    ));
                }
                Ok(Dropped::Script(name)) => {
                    self.edit_layer_mut("", |l| {
                        l.buttons.entry(pos).or_default().script = Some(name.clone());
                    });
                    self.info(msg!("status.dropped_script", pos = pos, name = name));
                }
                Ok(Dropped::Button(b)) => {
                    let Some(p) = button_pos else {
                        refused.push(file.display().to_string());
                        continue;
                    };
                    pos = p;
                    placed += 1;
                    self.edit_layer_mut("", |l| {
                        l.buttons.insert(pos, *b);
                    });
                    self.info(msg!(
                        "status.dropped_button",
                        pos = pos,
                        file = file.display()
                    ));
                }
                Err(e) => self.error(e),
            }
        }
        if !refused.is_empty() {
            self.error(msg!(
                "status.row_full",
                row = pos.row + 1,
                files = refused.join(", ")
            ));
        }
        self.selected = Some(pos);
    }

    fn apply(&mut self, action: CellAction) {
        match action {
            CellAction::Select(p) => self.selected = Some(p),
            CellAction::Create(p) => {
                self.edit_layer_mut("", |l| {
                    l.buttons.entry(p).or_default();
                });
                self.selected = Some(p);
            }
            CellAction::Delete(p) => self.edit_layer_mut("", |l| {
                l.buttons.remove(&p);
            }),
            CellAction::Copy(p) => {
                self.clipboard = self.edited_button(p).cloned();
                if self.clipboard.is_some() {
                    self.info(msg!("status.key_copied", pos = p));
                }
            }
            CellAction::Cut(p) => {
                self.clipboard = self.edited_button(p).cloned();
                self.apply(CellAction::Delete(p));
            }
            CellAction::Paste(p) => {
                if let Some(b) = self.clipboard.clone() {
                    self.edit_layer_mut("", |l| {
                        l.buttons.insert(p, b);
                    });
                }
            }
            CellAction::ToggleFill(p) => self.edit_layer_mut("", |l| {
                let filled = l.is_filled(p);
                l.set_filled(p, !filled);
            }),
            CellAction::FillRow(row, filled) => {
                let cols = self.grid.cols;
                self.edit_layer_mut("", |l| {
                    for c in 0..cols {
                        l.set_filled(Pos::new(row, c), filled);
                    }
                });
            }
            CellAction::Move(from, to) => {
                if from != to {
                    self.edit_layer_mut("", |l| {
                        let a = l.buttons.remove(&from);
                        if let Some(b) = l.buttons.remove(&to) {
                            l.buttons.insert(from, b);
                        }
                        if let Some(a) = a {
                            l.buttons.insert(to, a);
                        }
                    });
                    self.selected = Some(to);
                }
            }
            CellAction::Press(p) => self.press(p),
            CellAction::Release(p) => self.release(p),
        }
    }

    /// Presses a key. With deckoderd running the press goes to it; the preview
    /// runs it too, so that scripted keys show the same state.
    fn press(&mut self, pos: Pos) {
        self.sync_engine();
        self.sync_network();
        self.engine.press(pos);
        let invoked = self.engine.take_app_invocations();
        if self.live.is_connected() {
            // deckoderd runs the same key, and hands the command to the
            // application itself.
            self.recorder.launched.lock().unwrap().clear();
            self.recorder.opened.lock().unwrap().clear();
            if self.live.send(&Request::Press { pos }) {
                self.info(msg!("status.key_pressed_on_deck", pos = pos));
            }
            return;
        }
        let launched: Vec<String> = self
            .recorder
            .launched
            .lock()
            .unwrap()
            .drain(..)
            .map(|r| r.program)
            .collect();
        let opened: Vec<String> = self.recorder.opened.lock().unwrap().drain(..).collect();
        if let Some(p) = launched.first() {
            self.info(msg!("status.would_launch", program = p));
        } else if let Some(t) = opened.first() {
            self.info(msg!("status.would_open", target = t));
        } else if let Some(i) = invoked.first() {
            self.info(msg!(
                "status.would_invoke",
                command = i.command,
                app = i.app
            ));
        }
    }

    fn release(&mut self, pos: Pos) {
        self.sync_engine();
        self.sync_network();
        self.engine.release(pos);
        if self.live.is_connected() {
            self.live.send(&Request::Release { pos });
        }
    }

    /// Only one engine sends requests that change something. While deckoderd
    /// is connected, it runs the same keys for real (presses included): the
    /// preview still sends safe reads (HTTP GET and HEAD, bare TCP
    /// connections), so that its keys
    /// show live data, but any other request, whatever asks it (`init`,
    /// `tick`, a press, a callback), is answered with a failure instead of
    /// going out a second time. Without it, the preview is the only one and
    /// uses the network.
    fn sync_network(&mut self) {
        self.engine.set_network(if self.live.is_connected() {
            Network::ReadOnly(PREVIEW_OFFLINE.into())
        } else {
            Network::Online
        });
    }

    fn edited_button(&self, pos: Pos) -> Option<&Button> {
        self.layer_view(self.edit_layer.as_ref()?)?
            .buttons
            .get(&pos)
    }

    fn refresh_textures(&mut self, ctx: &egui::Context) {
        self.sync_engine();
        for (i, img) in self.engine.updates() {
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [img.width() as usize, img.height() as usize],
                img.as_raw(),
            );
            match &mut self.textures[i] {
                Some(t) => t.set(image, TextureOptions::LINEAR),
                slot => {
                    *slot =
                        Some(ctx.load_texture(format!("key-{i}"), image, TextureOptions::LINEAR));
                }
            }
        }
    }

    // ------------------------------------------------------------ panels

    fn top_bar(&mut self, ui: &mut Ui) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button(tr!("menu.file"), |ui| {
                if ui
                    .add(egui::Button::new(tr!("menu.save")).shortcut_text("Ctrl+S"))
                    .clicked()
                {
                    self.save();
                }
                if ui.button(tr!("menu.reload")).clicked() {
                    self.guard(Pending::Reload, ui.ctx());
                }
                if ui.button(tr!("menu.open_profile")).clicked()
                    && let Some(dir) = rfd::FileDialog::new()
                        .set_directory(&self.dir)
                        .pick_folder()
                {
                    self.guard(Pending::Open(dir), ui.ctx());
                }
                ui.separator();
                if ui.button(tr!("menu.quit")).clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button(tr!("menu.edit"), |ui| {
                if ui
                    .add_enabled(
                        self.doc.can_undo(),
                        egui::Button::new(tr!("menu.undo")).shortcut_text("Ctrl+Z"),
                    )
                    .clicked()
                {
                    self.doc.undo();
                }
                if ui
                    .add_enabled(
                        self.doc.can_redo(),
                        egui::Button::new(tr!("menu.redo")).shortcut_text(tr!("shortcut.redo")),
                    )
                    .clicked()
                {
                    self.doc.redo();
                }
                ui.separator();
                if let Some(p) = self.selected {
                    for (label, shortcut, a) in [
                        (tr!("common.copy"), "Ctrl+C", CellAction::Copy(p)),
                        (tr!("common.cut"), "Ctrl+X", CellAction::Cut(p)),
                        (tr!("common.paste"), "Ctrl+V", CellAction::Paste(p)),
                        (
                            tr!("common.delete"),
                            tr!("shortcut.delete"),
                            CellAction::Delete(p),
                        ),
                    ] {
                        if ui
                            .add(egui::Button::new(label).shortcut_text(shortcut))
                            .clicked()
                        {
                            self.apply(a);
                        }
                    }
                }
            });
            ui.separator();
            let before = self.mode;
            ui.selectable_value(&mut self.mode, Mode::Edit, tr!("mode.edit"))
                .on_hover_text(tr!("mode.edit_tip"));
            ui.selectable_value(&mut self.mode, Mode::Test, tr!("mode.test"))
                .on_hover_text(tr!("mode.test_tip"));
            if self.mode != before {
                self.drag_from = None;
                match self.mode {
                    Mode::Edit => self.show_edit_layer(),
                    Mode::Test => self.live_stack_version = 0,
                }
            }
            ui.separator();
            // Undone back to what is on disk: nothing is left to write.
            if self.save_failed && self.doc.is_dirty() {
                ui.label(RichText::new(tr!("top.profile_unsaved")).color(SELECTED))
                    .on_hover_text(self.status.message.text());
            }
            if self.scripts.is_dirty() {
                ui.label(RichText::new(tr!("top.script_unsaved")).color(SELECTED))
                    .on_hover_text(tr!("top.script_unsaved_hint"));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                language::selector(ui);
                ui.separator();
                ui.label(RichText::new(self.dir.display().to_string()).weak());
            });
        });
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let color = if self.status.error {
                Color32::from_rgb(240, 90, 90)
            } else {
                ui.visuals().text_color()
            };
            ui.label(RichText::new(self.status.message.text()).color(color));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let live = self.live.state();
                let text = match (live.connected, &live.device) {
                    (false, _) => tr!("status.daemon_off").to_string(),
                    (true, None) => tr!("status.daemon_no_deck").to_string(),
                    (true, Some(m)) => tr!("status.daemon_deck", model = m),
                };
                let mut label = ui.label(RichText::new(text).weak());
                if let Some((ok, msg)) = &live.profile {
                    label = label.on_hover_text(if *ok {
                        msg.clone()
                    } else {
                        tr!("status.reload_refused", message = msg)
                    });
                }
                let _ = label;
                let warnings = self.doc.profile.warnings();
                if !warnings.is_empty() {
                    ui.separator();
                    ui.label(
                        RichText::new(tr!("status.warnings", n = warnings.len())).color(SELECTED),
                    )
                    .on_hover_text(warnings.join("\n"));
                }
                let errors = self.engine.script_errors();
                if let Some(first) = errors.first() {
                    ui.separator();
                    let text: Vec<String> = errors
                        .iter()
                        .map(|e| match &e.key {
                            Some((l, p)) => {
                                tr!(
                                    "status.script_error_at",
                                    layer = l,
                                    pos = p,
                                    message = e.message
                                )
                            }
                            None => e.message.clone(),
                        })
                        .collect();
                    if ui
                        .link(
                            RichText::new(tr!("status.script_errors", n = errors.len()))
                                .color(Color32::from_rgb(240, 90, 90)),
                        )
                        .on_hover_text(text.join("\n"))
                        .clicked()
                    {
                        let name = first.script.clone();
                        self.open_script(&name);
                    }
                }
            });
        });
    }

    fn layers_panel(&mut self, ui: &mut Ui) {
        ui.heading(tr!("layers.title"));
        ui.label(RichText::new(tr!("layers.order")).weak());
        ui.add_space(4.0);
        self.sync_engine();
        let order: Vec<String> = self.engine.stack().order().iter().rev().cloned().collect();
        let live = self.mode == Mode::Test && self.live.is_connected();
        for name in order {
            ui.horizontal(|ui| {
                let mut visible = self.engine.stack().is_visible(&name);
                if ui
                    .checkbox(&mut visible, "")
                    .on_hover_text(tr!("layers.visible_tip"))
                    .changed()
                {
                    let op = if visible {
                        LayerOp::Show
                    } else {
                        LayerOp::Hide
                    };
                    if live {
                        self.live.send(&Request::Layer {
                            op,
                            layer: name.clone(),
                        });
                    } else {
                        self.engine.layer_op(op, &name);
                    }
                }
                let editing = self.edit_layer.as_deref() == Some(name.as_str());
                let mut text = RichText::new(&name);
                if editing {
                    text = text.strong().color(ACCENT);
                }
                if ui
                    .selectable_label(editing, text)
                    .on_hover_text(tr!("layers.edit_tip"))
                    .clicked()
                {
                    self.edit_layer = Some(name.clone());
                    self.mode = Mode::Edit;
                    self.show_edit_layer();
                }
                if self.doc.profile.settings.stack.contains(&name) {
                    ui.label(RichText::new(tr!("layers.at_start")).small().weak());
                }
                if self.is_generated(&name) {
                    ui.label(RichText::new(tr!("layers.generated")).small().color(ACCENT))
                        .on_hover_text(tr!("layers.generated_tip", name = name));
                }
            });
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.button(tr!("layers.new")).clicked() {
                self.dialog = Some(Dialog::NewLayer {
                    name: String::new(),
                    error: None,
                    generated: false,
                });
            }
            if let Some(name) = self.edit_layer.clone()
                && !self.is_generated(&name)
            {
                if ui.button(tr!("common.rename")).clicked() {
                    self.dialog = Some(Dialog::RenameLayer {
                        old: name.clone(),
                        new: name.clone(),
                        error: None,
                    });
                }
                if ui.button(tr!("common.delete")).clicked() {
                    let refs = self.layers_referring_to(&name);
                    self.dialog = Some(Dialog::DeleteLayer { name, refs });
                }
            }
        });

        let Some(name) = self.edit_layer.clone() else {
            return;
        };
        ui.separator();
        ui.label(RichText::new(tr!("layer.title", name = name)).strong());
        let mut at_start = self.doc.profile.settings.stack.contains(&name);
        if ui
            .checkbox(&mut at_start, tr!("layer.visible_at_start"))
            .on_hover_text(tr!("layer.visible_at_start_tip"))
            .changed()
        {
            let n = name.clone();
            self.edit("", |p| {
                p.settings.stack.retain(|s| *s != n);
                if at_start {
                    p.settings.stack.push(n);
                }
            });
        }
        if self.is_generated(&name) {
            let count = self.layer_view(&name).map_or(0, |l| l.buttons.len());
            ui.label(
                RichText::new(tr!("layer.generated_summary", name = name, count = count)).weak(),
            );
            // One under the other: side by side they would widen the panel.
            if ui.button(tr!("layer.edit_script")).clicked() {
                self.open_script(&code::layer_script(&name));
            }
            if ui
                .button(tr!("layer.convert"))
                .on_hover_text(tr!("layer.convert_tip"))
                .clicked()
            {
                self.convert_layer(&name);
            }
        } else if let Some(layer) = self.doc.profile.layers.get(&name) {
            let old = layer.background;
            let focus = layer.focus.clone();
            let context = layer.context.clone();
            let summary = tr!(
                "layer.summary",
                keys = layer.buttons.len(),
                cells = layer.fill_cells().len()
            );
            let default = self
                .doc
                .profile
                .settings
                .style
                .background
                .unwrap_or(Color::BLACK);
            let mut bg = old;
            widgets::opt_color(ui, tr!("layer.background"), &mut bg, default);
            if bg != old {
                self.edit_layer_mut(&format!("layer-bg {name}"), |l| l.background = bg);
            }
            if let Some(list) = widgets::focus_editor(ui, &name, &focus) {
                self.edit_layer_mut(&format!("layer-focus {name}"), |l| l.focus = list);
            }
            let apps = self.live.state().app_per_name();
            if let Some(c) = widgets::context_editor(ui, &name, &context, &apps) {
                self.edit_layer_mut(&format!("layer-context {name}"), |l| l.context = c);
            }
            ui.label(RichText::new(summary).weak());
        }
        ui.add_space(4.0);
        ui.label(RichText::new(tr!("layer.groups")).strong())
            .on_hover_text(tr!("layer.groups_tip"));
        let groups: Vec<(String, bool)> = self
            .doc
            .profile
            .settings
            .groups
            .iter()
            .map(|(g, m)| (g.clone(), m.contains(&name)))
            .collect();
        for (group, member) in groups {
            let mut m = member;
            if ui.checkbox(&mut m, &group).changed() {
                let n = name.clone();
                self.edit("", |p| {
                    let members = p.settings.groups.entry(group).or_default();
                    members.retain(|x| *x != n);
                    if m {
                        members.push(n);
                    }
                });
            }
        }
        if ui.small_button(tr!("layer.new_group")).clicked() {
            self.dialog = Some(Dialog::NewGroup {
                name: String::new(),
            });
        }
        ui.add_space(8.0);
        self.apps_section(ui);
    }

    /// Applications connected to the daemon through their plugin, and what
    /// each one reports: what a layer's context conditions are checked against.
    fn apps_section(&self, ui: &mut Ui) {
        ui.label(RichText::new(tr!("apps.title")).strong())
            .on_hover_text(tr!("apps.title_tip"));
        let live = self.live.state();
        if !live.connected {
            ui.label(RichText::new(tr!("apps.no_daemon")).weak());
            return;
        }
        if live.apps.is_empty() {
            ui.label(RichText::new(tr!("apps.none")).weak());
            return;
        }
        for a in &live.apps {
            let mut title = a.app.clone();
            if let Some(v) = &a.version {
                title.push_str(&format!(" {v}"));
            }
            if a.focused {
                title.push_str(&format!(" ● {}", tr!("apps.focused")));
            }
            egui::CollapsingHeader::new(title)
                .id_salt(("app", &a.app, a.pid))
                .show(ui, |ui| {
                    if a.context.is_empty() {
                        ui.label(RichText::new(tr!("apps.empty_context")).weak());
                    }
                    for (k, v) in &a.context {
                        ui.label(RichText::new(format!("{k} = {}", v.display())).monospace());
                    }
                    let enabled = a.commands.iter().filter(|c| c.enabled).count();
                    ui.label(
                        RichText::new(tr!(
                            "apps.commands",
                            count = a.commands.len(),
                            enabled = enabled
                        ))
                        .weak(),
                    );
                });
        }
    }

    fn inspector(&mut self, ui: &mut Ui) {
        let layers = self.layer_names();
        let defaults = self.doc.profile.settings.style.clone();
        let dir = self.dir.clone();
        let favicons = self.engine.favicons();
        let apps = self.live.state().app_per_name();
        let cx = WContext {
            layers: &layers,
            defaults: &defaults,
            profile_dir: &dir,
            favicons: Some(&favicons),
            apps: &apps,
        };
        let mut status = None;

        let (Some(pos), Some(layer), Mode::Edit) =
            (self.selected, self.edit_layer.clone(), self.mode)
        else {
            ui.heading(tr!("inspector.deck_settings"));
            ui.label(RichText::new(tr!("inspector.select_key")).weak());
            ui.add_space(6.0);
            let mut s = self.doc.profile.settings.clone();
            widgets::settings_editor(ui, &mut s);
            if s != self.doc.profile.settings {
                self.edit("settings", |p| p.settings = s);
            }
            return;
        };

        ui.heading(tr!("inspector.key", pos = pos));
        ui.label(RichText::new(tr!("layer.title", name = layer)).color(ACCENT));
        ui.add_space(4.0);

        if self.is_generated(&layer) {
            ui.label(RichText::new(tr!("inspector.generated_layer", layer = layer)).weak());
            if let Some(b) = self.edited_button(pos) {
                ui.add_space(4.0);
                egui::Grid::new("generated-key")
                    .num_columns(2)
                    .show(ui, |ui| {
                        let row = |ui: &mut Ui, k: &str, v: String| {
                            ui.label(k);
                            ui.label(RichText::new(v).monospace());
                            ui.end_row();
                        };
                        if let Some(t) = &b.appearance.text {
                            row(ui, tr!("inspector.text"), t.replace('\n', " ⏎ "));
                        }
                        if let Some(i) = &b.appearance.icon {
                            row(ui, tr!("inspector.icon"), i.clone());
                        }
                        if let Some(a) = &b.action {
                            row(
                                ui,
                                tr!("inspector.action"),
                                toml::Value::try_from(a)
                                    .map(|v| v.to_string())
                                    .unwrap_or_default(),
                            );
                        }
                        if let Some(sc) = &b.script {
                            row(ui, tr!("inspector.script"), sc.clone());
                        }
                    });
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button(tr!("layer.edit_script")).clicked() {
                    self.open_script(&code::layer_script(&layer));
                }
                if ui.button(tr!("layer.convert")).clicked() {
                    self.convert_layer(&layer);
                }
            });
            return;
        }

        let Some(button) = self.edited_button(pos).cloned() else {
            match self.engine.layer_at(pos) {
                Some(other) if other != layer => {
                    ui.label(tr!("inspector.shows_layer", layer = other));
                }
                _ => {
                    ui.label(tr!("inspector.no_button"));
                }
            }
            ui.add_space(6.0);
            if ui.button(tr!("inspector.create_button")).clicked() {
                self.apply(CellAction::Create(pos));
            }
            let profile = self.doc.profile.clone();
            let typed: Vec<(String, deckoder_script::ButtonType)> = profile
                .script_names()
                .into_iter()
                .filter_map(|n| {
                    let t = self.scripts.button_type(&profile, &n)?;
                    Some((n, t))
                })
                .collect();
            if !typed.is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new(tr!("inspector.typed_buttons")).strong());
                for (name, t) in typed {
                    let label = if t.label.is_empty() {
                        name.clone()
                    } else {
                        t.label.clone()
                    };
                    let mut r = ui.button(label);
                    if !t.description.is_empty() {
                        r = r.on_hover_text(&t.description);
                    }
                    if r.clicked() {
                        self.edit_layer_mut("", |l| {
                            l.buttons.insert(
                                pos,
                                Button {
                                    script: Some(name),
                                    ..Default::default()
                                },
                            );
                        });
                    }
                }
            }
            let filled = self
                .doc
                .profile
                .layers
                .get(&layer)
                .is_some_and(|l| l.is_filled(pos));
            let mut f = filled;
            if ui
                .checkbox(&mut f, tr!("inspector.covered"))
                .on_hover_text(tr!("inspector.covered_tip"))
                .changed()
            {
                self.apply(CellAction::ToggleFill(pos));
            }
            ui.add_space(8.0);
            ui.label(RichText::new(tr!("inspector.hint")).weak());
            return;
        };

        let mut b = button.clone();
        let mut script_names = self.doc.profile.script_names();
        script_names.extend(self.scripts.names().cloned());
        script_names.sort();
        script_names.dedup();
        let all_errors = self.engine.script_errors();
        let errors: Vec<&deckoder_engine::ScriptError> = all_errors
            .iter()
            .filter(|e| {
                Some(&e.script) == button.script.as_ref()
                    && e.key.as_ref().is_none_or(|k| *k == (layer.clone(), pos))
            })
            .collect();
        let btype = button
            .script
            .as_ref()
            .and_then(|n| self.scripts.button_type(&self.doc.profile, n));
        let mut script_ui = ScriptUi::None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::CollapsingHeader::new(tr!("inspector.appearance"))
                .id_salt("appearance-section")
                .default_open(true)
                .show(ui, |ui| {
                    widgets::appearance_editor(ui, &mut b.appearance, &cx, &mut status);
                });
            egui::CollapsingHeader::new(tr!("inspector.action"))
                .id_salt("action-section")
                .default_open(true)
                .show(ui, |ui| {
                    widgets::action_editor(ui, &mut b.action, &cx);
                });
            egui::CollapsingHeader::new(tr!("inspector.highlight"))
                .id_salt("active-section")
                .default_open(b.active.is_some())
                .show(ui, |ui| {
                    widgets::active_editor(ui, &mut b, &cx);
                });
            egui::CollapsingHeader::new(match &btype {
                Some(t) if !t.label.is_empty() => tr!("inspector.script_named", label = t.label),
                _ => tr!("inspector.script").to_string(),
            })
            .id_salt("script-section")
            .default_open(b.script.is_some())
            .show(ui, |ui| {
                script_ui = code::script_section(
                    ui,
                    &format!("{layer} {pos}"),
                    &mut b,
                    &script_names,
                    btype.as_ref(),
                    &layers,
                    &errors,
                    &mut self.new_param,
                );
            });
            ui.add_space(8.0);
            if ui.button(tr!("inspector.delete_button")).clicked() {
                self.apply(CellAction::Delete(pos));
            }
        });
        if b != button {
            self.edit_layer_mut(&format!("button {layer} {pos}"), |l| {
                l.buttons.insert(pos, b);
            });
        }
        if let Some(e) = status {
            self.error(e);
        }
        match script_ui {
            ScriptUi::None => {}
            ScriptUi::Open(name) => self.open_script(&name),
            ScriptUi::New => {
                self.dialog = Some(Dialog::NewScript {
                    name: String::new(),
                    error: None,
                    target: Some((layer, pos)),
                })
            }
        }
    }

    /// The deck. Returns the key under the pointer.
    fn grid_ui(&mut self, ui: &mut Ui) -> Option<Pos> {
        let device = self.live.state().device;
        let banner = match (self.mode, self.live.is_connected(), device) {
            (Mode::Edit, ..) => None,
            (Mode::Test, true, Some(_)) => Some(tr!("grid.test_deck")),
            (Mode::Test, true, None) => Some(tr!("grid.test_daemon")),
            (Mode::Test, false, _) => Some(tr!("grid.test_simulation")),
        };
        if let Some(b) = banner {
            ui.label(RichText::new(b).color(ACCENT));
        }

        let (rows, cols) = (self.grid.rows as f32, self.grid.cols as f32);
        let avail = ui.available_size();
        let gap = 12.0;
        // Room around the panel for the row and column numbers.
        let margin = 28.0;
        let key = ((avail.x - 2.0 * margin - gap * (cols + 1.0)) / cols)
            .min((avail.y - 2.0 * margin - gap * (rows + 1.0)) / rows)
            .clamp(36.0, 150.0);
        let total = vec2(cols * (key + gap) + gap, rows * (key + gap) + gap);
        let (full, _) = ui.allocate_exact_size(avail, Sense::hover());
        let panel = Rect::from_center_size(full.center(), total);
        let painter = ui.painter_at(full);
        painter.rect_filled(panel, 14.0, Color32::from_rgb(30, 30, 34));

        let edit = self.mode == Mode::Edit;
        let edited = self.edit_layer.clone();
        let edited_layer = edited.as_ref().and_then(|n| self.layer_view(n)).cloned();
        let pointer = ui.input(|i| i.pointer.hover_pos());
        let mut hovered = None;
        let mut actions = Vec::new();

        let cell_rect = |p: Pos| {
            let min = panel.min
                + vec2(
                    gap + p.col as f32 * (key + gap),
                    gap + p.row as f32 * (key + gap),
                );
            Rect::from_min_size(min, Vec2::splat(key))
        };

        for i in 0..self.grid.key_count() {
            let pos = Pos::from_index(i, self.grid.cols);
            let rect = cell_rect(pos);
            if pointer.is_some_and(|p| rect.contains(p)) {
                hovered = Some(pos);
            }
            let resp = ui.interact(
                rect,
                ui.scope_id().with(("key", i)),
                Sense::click_and_drag(),
            );
            let shown_layer = self.engine.layer_at(pos).map(str::to_owned);
            let foreign = edit && shown_layer.is_some() && shown_layer != edited;
            let tint = if foreign {
                Color32::from_gray(70)
            } else {
                Color32::WHITE
            };
            match &self.textures[i] {
                Some(t) if shown_layer.is_some() => {
                    painter.image(
                        t.id(),
                        rect,
                        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                        tint,
                    );
                }
                _ => {
                    painter.rect_filled(rect, key * 0.18, Color32::from_rgb(12, 12, 14));
                }
            }
            if let Some(l) = &edited_layer
                && edit
            {
                if l.buttons.contains_key(&pos) {
                    painter.rect_stroke(
                        rect.shrink(1.0),
                        key * 0.18,
                        Stroke::new(1.5, ACCENT.gamma_multiply(0.7)),
                        StrokeKind::Inside,
                    );
                } else if l.is_filled(pos) {
                    painter.rect_stroke(
                        rect.shrink(1.0),
                        key * 0.18,
                        Stroke::new(1.0, ACCENT.gamma_multiply(0.35)),
                        StrokeKind::Inside,
                    );
                }
            }
            if edit
                && edited_layer
                    .as_ref()
                    .and_then(|l| l.buttons.get(&pos))
                    .is_some_and(|b| b.script.is_some())
            {
                // A dot in the rounded corner, clear of the key's text.
                let c = pos2(rect.min.x + key * 0.07, rect.min.y + key * 0.07);
                painter.circle_filled(c, (key * 0.045).max(3.0), ACCENT);
            }
            if edit && self.selected == Some(pos) {
                painter.rect_stroke(
                    rect.expand(3.0),
                    key * 0.2,
                    Stroke::new(3.0, SELECTED),
                    StrokeKind::Outside,
                );
            }
            if resp.hovered() && !edit {
                painter.rect_stroke(
                    rect,
                    key * 0.18,
                    Stroke::new(2.0, ACCENT),
                    StrokeKind::Inside,
                );
            }

            if edit {
                if resp.clicked() {
                    actions.push(CellAction::Select(pos));
                }
                if resp.double_clicked() && self.edited_button(pos).is_none() {
                    actions.push(CellAction::Create(pos));
                }
                if resp.drag_started() && self.edited_button(pos).is_some() {
                    self.drag_from = Some(pos);
                    actions.push(CellAction::Select(pos));
                }
                let has_button = self.edited_button(pos).is_some();
                let filled = edited_layer.as_ref().is_some_and(|l| l.is_filled(pos));
                let clip = self.clipboard.is_some();
                resp.context_menu(|ui| {
                    if !has_button && ui.button(tr!("grid.new_button")).clicked() {
                        actions.push(CellAction::Create(pos));
                    }
                    if has_button {
                        if ui.button(tr!("common.copy")).clicked() {
                            actions.push(CellAction::Copy(pos));
                        }
                        if ui.button(tr!("common.cut")).clicked() {
                            actions.push(CellAction::Cut(pos));
                        }
                    }
                    if clip && ui.button(tr!("common.paste")).clicked() {
                        actions.push(CellAction::Paste(pos));
                    }
                    if has_button && ui.button(tr!("inspector.delete_button")).clicked() {
                        actions.push(CellAction::Delete(pos));
                    }
                    ui.separator();
                    let label = if filled {
                        tr!("grid.uncover_cell")
                    } else {
                        tr!("grid.cover_cell")
                    };
                    if ui.button(label).clicked() {
                        actions.push(CellAction::ToggleFill(pos));
                    }
                    if ui
                        .button(tr!("grid.cover_row", row = pos.row + 1))
                        .clicked()
                    {
                        actions.push(CellAction::FillRow(pos.row, true));
                    }
                    if ui
                        .button(tr!("grid.uncover_row", row = pos.row + 1))
                        .clicked()
                    {
                        actions.push(CellAction::FillRow(pos.row, false));
                    }
                });
            } else if resp.is_pointer_button_down_on() && self.pressed.is_none() {
                // Down and up are separate, as on the deck: scripts get both.
                self.pressed = Some(pos);
                actions.push(CellAction::Press(pos));
            }
        }

        // Row and column numbers, as written in the profile files.
        let label_color = Color32::from_gray(120);
        for c in 0..self.grid.cols {
            let r = cell_rect(Pos::new(0, c));
            painter.text(
                pos2(r.center().x, panel.min.y - 4.0),
                Align2::CENTER_BOTTOM,
                (c + 1).to_string(),
                FontId::proportional(12.0),
                label_color,
            );
        }
        for row in 0..self.grid.rows {
            let r = cell_rect(Pos::new(row, 0));
            painter.text(
                pos2(panel.min.x - 6.0, r.center().y),
                Align2::RIGHT_CENTER,
                (row + 1).to_string(),
                FontId::proportional(12.0),
                label_color,
            );
        }

        // Dragging a button: a ghost follows the pointer, release drops it.
        if let Some(from) = self.drag_from {
            if let (Some(p), Some(t)) = (pointer, &self.textures[from.index(self.grid.cols)]) {
                let ghost = Rect::from_center_size(p, Vec2::splat(key * 0.8));
                ui.ctx()
                    .layer_painter(egui::LayerId::new(
                        egui::Order::Tooltip,
                        ui.scope_id().with("ghost"),
                    ))
                    .image(
                        t.id(),
                        ghost,
                        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                        Color32::from_white_alpha(200),
                    );
            }
            if ui.input(|i| i.pointer.any_released()) {
                if let Some(to) = hovered {
                    actions.push(CellAction::Move(from, to));
                }
                self.drag_from = None;
            }
        }

        if let Some(p) = self.pressed
            && !ui.input(|i| i.pointer.any_down())
        {
            self.pressed = None;
            actions.push(CellAction::Release(p));
        }
        if let Some(p) = self.pressed {
            painter.rect_stroke(
                cell_rect(p),
                key * 0.18,
                Stroke::new(3.0, Color32::WHITE),
                StrokeKind::Inside,
            );
        }

        for a in actions {
            self.apply(a);
        }
        hovered
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialog.take() else {
            return;
        };
        let mut keep = true;
        // The changes were saved or discarded: on with what was asked.
        let mut go_on = false;
        egui::Modal::new(egui::Id::unique("deckoder-dialog")).show(ctx, |ui| {
            ui.set_width(340.0);
            match &mut dialog {
                Dialog::NewLayer {
                    name,
                    error,
                    generated,
                } => {
                    ui.heading(tr!("dialog.new_layer"));
                    let r = ui.text_edit_singleline(name).text_menu();
                    r.request_focus();
                    ui.checkbox(generated, tr!("dialog.generated"))
                        .on_hover_text(tr!("dialog.generated_tip"));
                    if let Some(e) = error {
                        ui.colored_label(Color32::from_rgb(240, 90, 90), e.as_str());
                    }
                    ui.horizontal(|ui| {
                        let enter = ui.input(|i| i.key_pressed(Key::Enter));
                        if ui.button(tr!("common.create")).clicked() || enter {
                            let mut p = self.doc.profile.clone();
                            match p.add_layer(name.trim()) {
                                Ok(()) => {
                                    let n = name.trim().to_owned();
                                    if *generated {
                                        if let Some(l) = p.layers.get_mut(&n) {
                                            l.generated = true;
                                        }
                                        // Its generator is on disk before the
                                        // layer that refers to it.
                                        let script = code::layer_script(&n);
                                        let made = self.scripts.open(&p, &script).and_then(|()| {
                                            self.scripts.write_new_file(&p, &script)
                                        });
                                        self.after_write();
                                        if let Err(e) = made {
                                            *error = Some(e);
                                            return;
                                        }
                                    }
                                    self.edit("", |prof| *prof = p);
                                    if *generated {
                                        self.doc.adopt_generated(&n);
                                    }
                                    self.edit_layer = Some(n);
                                    self.show_edit_layer();
                                    keep = false;
                                }
                                Err(e) => *error = Some(e.to_string()),
                            }
                        }
                        if ui.button(tr!("common.cancel")).clicked() {
                            keep = false;
                        }
                    });
                }
                Dialog::RenameLayer { old, new, error } => {
                    ui.heading(tr!("dialog.rename", name = old));
                    ui.text_edit_singleline(new).text_menu().request_focus();
                    ui.label(RichText::new(tr!("dialog.rename_note")).weak());
                    if let Some(e) = error {
                        ui.colored_label(Color32::from_rgb(240, 90, 90), e.as_str());
                    }
                    ui.horizontal(|ui| {
                        let enter = ui.input(|i| i.key_pressed(Key::Enter));
                        if (ui.button(tr!("common.rename")).clicked() || enter)
                            && self.blocked.is_none()
                        {
                            match self.rename_layer(old, new.trim()) {
                                Ok(()) => keep = false,
                                Err(e) => *error = Some(e.to_string()),
                            }
                        }
                        if ui.button(tr!("common.cancel")).clicked() {
                            keep = false;
                        }
                    });
                }
                Dialog::DeleteLayer { name, refs } => {
                    ui.heading(tr!("dialog.delete", name = name));
                    ui.label(tr!("dialog.delete_note"));
                    if !refs.is_empty() {
                        ui.colored_label(
                            SELECTED,
                            tr!("dialog.delete_refs", layers = refs.join(", ")),
                        );
                    }
                    ui.horizontal(|ui| {
                        if ui.button(tr!("common.delete")).clicked() {
                            let n = name.clone();
                            self.edit("", |p| {
                                p.remove_layer(&n);
                            });
                            self.edit_layer = None;
                            self.pick_edit_layer();
                            keep = false;
                        }
                        if ui.button(tr!("common.cancel")).clicked() {
                            keep = false;
                        }
                    });
                }
                Dialog::NewScript {
                    name,
                    error,
                    target,
                } => {
                    ui.heading(tr!("dialog.new_script"));
                    ui.text_edit_singleline(name).text_menu().request_focus();
                    ui.label(
                        RichText::new(tr!(
                            "dialog.new_script_note",
                            dir = deckoder_model::SCRIPTS_DIR,
                            ext = deckoder_model::SCRIPT_EXT
                        ))
                        .weak(),
                    );
                    if let Some(e) = error {
                        ui.colored_label(Color32::from_rgb(240, 90, 90), e.as_str());
                    }
                    ui.horizontal(|ui| {
                        let enter = ui.input(|i| i.key_pressed(Key::Enter));
                        if ui.button(tr!("common.create")).clicked() || enter {
                            let n = name.trim().to_owned();
                            let made = self.scripts.create(&self.doc.profile, &n);
                            self.after_write();
                            match made {
                                Ok(()) => {
                                    if let Some((layer, pos)) = target.clone() {
                                        self.edit("", |p| {
                                            if let Some(l) = p.layers.get_mut(&layer) {
                                                l.buttons.entry(pos).or_default().script =
                                                    Some(n.clone());
                                            }
                                        });
                                    }
                                    keep = false;
                                }
                                Err(e) => *error = Some(e),
                            }
                        }
                        if ui.button(tr!("common.cancel")).clicked() {
                            keep = false;
                        }
                    });
                }
                Dialog::NewGroup { name } => {
                    ui.heading(tr!("dialog.new_group"));
                    ui.text_edit_singleline(name).text_menu().request_focus();
                    ui.horizontal(|ui| {
                        let enter = ui.input(|i| i.key_pressed(Key::Enter));
                        let n = name.trim().to_owned();
                        if (ui.button(tr!("common.create")).clicked() || enter) && !n.is_empty() {
                            let layer = self.edit_layer.clone();
                            self.edit("", |p| {
                                let m = p.settings.groups.entry(n).or_default();
                                if let Some(l) = layer
                                    && !m.contains(&l)
                                {
                                    m.push(l);
                                }
                            });
                            keep = false;
                        }
                        if ui.button(tr!("common.cancel")).clicked() {
                            keep = false;
                        }
                    });
                }
                Dialog::Unsaved(then) => {
                    ui.heading(match (self.doc.is_dirty(), self.scripts.is_dirty()) {
                        (true, true) => tr!("dialog.unsaved"),
                        (false, true) => tr!("dialog.unsaved_scripts"),
                        _ => tr!("dialog.unsaved_profile"),
                    });
                    let (save, discard) = match then {
                        Pending::Quit => (
                            tr!("dialog.save_and_quit"),
                            tr!("dialog.quit_without_saving"),
                        ),
                        Pending::Reload => (
                            tr!("dialog.save_and_reload"),
                            tr!("dialog.reload_without_saving"),
                        ),
                        Pending::Open(_) => (
                            tr!("dialog.save_and_open"),
                            tr!("dialog.open_without_saving"),
                        ),
                    };
                    ui.horizontal(|ui| {
                        if ui.button(save).clicked() {
                            self.save();
                            if !self.is_dirty() {
                                go_on = true;
                            }
                            keep = false;
                        }
                        if ui.button(discard).clicked() {
                            go_on = true;
                            keep = false;
                        }
                        if ui.button(tr!("common.cancel")).clicked() {
                            keep = false;
                        }
                    });
                }
            }
            if ui.input(|i| i.key_pressed(Key::Escape)) {
                keep = false;
            }
        });
        if keep {
            self.dialog = Some(dialog);
        } else if go_on && let Dialog::Unsaved(then) = dialog {
            self.proceed(then, ctx);
        }
    }

    fn blocked_ui(&mut self, ui: &mut Ui, message: String) {
        egui::CentralPanel::default_margins().show(ui, |ui| {
            // The menu bar, with the language, is not drawn on this screen.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                language::selector(ui);
            });
            ui.heading(tr!("blocked.title"));
            ui.label(tr!("blocked.dir", dir = self.dir.display()));
            ui.add_space(8.0);
            ui.label(
                RichText::new(message)
                    .monospace()
                    .color(Color32::from_rgb(240, 90, 90)),
            );
            ui.add_space(8.0);
            ui.label(tr!("blocked.fix"));
            if ui.button(tr!("blocked.retry")).clicked() {
                self.reload_from_disk();
            }
        });
    }
}

impl eframe::App for EditorApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        #[cfg(feature = "screenshot")]
        crate::screenshot::step(self, &ctx);
        self.poll_files();
        self.poll_live();
        if ctx.input(|i| i.viewport().close_requested())
            && self.blocked.is_none()
            && !self.quit_confirmed
            && (!self.flush() || self.scripts.is_dirty())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.dialog = Some(Dialog::Unsaved(Pending::Quit));
        }
        if let Some(message) = self.blocked.clone() {
            if Profile::load(&self.dir).is_ok() {
                self.reload_from_disk();
            } else {
                self.blocked_ui(ui, message);
                ctx.request_repaint_after(Duration::from_secs(1));
                return;
            }
        }
        if self.dialog.is_none() {
            self.shortcuts(&ctx);
        }
        self.pick_edit_layer();
        if self
            .selected
            .is_some_and(|p| p.row >= self.grid.rows || p.col >= self.grid.cols)
        {
            self.selected = None;
        }

        egui::Panel::top("top").show(ui, |ui| self.top_bar(ui));
        if self.disk_changed {
            egui::Panel::top("disk").show(ui, |ui| {
                ui.horizontal(|ui| {
                    let files: Vec<String> = self
                        .conflicts
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect();
                    ui.colored_label(SELECTED, tr!("disk.changed"))
                        .on_hover_text(tr!("disk.changed_files", files = files.join(", ")));
                    if ui
                        .button(tr!("disk.reload"))
                        .on_hover_text(tr!("disk.reload_hint"))
                        .clicked()
                    {
                        self.reload_from_disk();
                    }
                    if ui
                        .button(tr!("disk.keep"))
                        .on_hover_text(tr!("disk.keep_hint"))
                        .clicked()
                    {
                        self.keep_mine();
                    }
                });
            });
        }
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        if self.scripts.open.is_some() {
            let errors = self.engine.script_errors();
            let log = self.engine.script_log();
            let action = egui::Panel::bottom("code")
                .resizable(true)
                .default_size(340.0)
                .show(ui, |ui| {
                    code::code_panel(ui, &mut self.scripts, &errors, &log)
                })
                .inner;
            match action {
                CodeAction::None => {}
                CodeAction::Save => self.save(),
                CodeAction::Close => self.scripts.open = None,
            }
        }
        egui::Panel::left("layers")
            .resizable(true)
            .default_size(230.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.layers_panel(ui));
            });
        egui::Panel::right("inspector")
            .resizable(true)
            .default_size(360.0)
            .show(ui, |ui| self.inspector(ui));
        self.run_scripts(&ctx);
        self.refresh_textures(&ctx);
        let hovered = egui::CentralPanel::default_margins()
            .show(ui, |ui| self.grid_ui(ui))
            .inner;
        self.dropped_files(&ctx, hovered);
        self.dialogs(&ctx);
        self.autosave(&ctx);
        self.refresh_textures(&ctx);
        if self.drag_from.is_some() || self.pressed.is_some() {
            ctx.request_repaint();
        }
    }
}

impl EditorApp {
    /// Runs the scripts in the preview: unsaved text first, then due ticks.
    fn run_scripts(&mut self, ctx: &egui::Context) {
        self.sync_engine();
        self.engine.set_script_sources(self.scripts.sources());
        // Icons refreshed from the inspector: the deck downloads them too.
        for url in self.engine.favicons().take_requested() {
            self.live.send(&Request::RefreshFavicon { url });
        }
        // A secret stored from a parameter field: the preview and the deck read
        // the keyring again.
        if crate::code::take_secrets_changed(ctx) {
            self.engine.forget_secrets();
            self.live.send(&Request::SecretsChanged);
        }
        self.sync_network();
        let now = Instant::now();
        self.engine.tick(now);
        // Commands a script hands to an application outside a press: deckoderd
        // runs the same scripts, the preview drops them.
        self.engine.take_app_invocations();
        if let Some(next) = self.engine.next_tick() {
            ctx.request_repaint_after(next.saturating_duration_since(now));
        }
    }
}

/// Why the preview's scripts get no answer while deckoderd is connected.
///
/// Not translated: scripts read it in `r.error`, and the README documents it;
/// the same profile must see the same value whatever the editor's language.
const PREVIEW_OFFLINE: &str = "aperçu : seul le deck envoie cette requête";

/// The engine of the preview, whose launches are only recorded. It starts
/// offline: whether deckoderd runs the same keys is not known yet, and the
/// first frame decides (see [`EditorApp::sync_network`]) before any tick.
fn preview_engine(
    profile: &Profile,
    grid: Grid,
    favicon_dir: Option<PathBuf>,
) -> (Engine, Arc<RecordingPlatform>) {
    let recorder = Arc::new(RecordingPlatform::default());
    let mut engine = Engine::with_network(
        profile.clone(),
        grid,
        Box::new(recorder.clone()),
        Network::ReadOnly(PREVIEW_OFFLINE.into()),
    );
    if let Some(dir) = favicon_dir {
        engine.enable_favicons(dir);
    }
    (engine, recorder)
}

fn open_document(dir: &Path) -> Result<Document, String> {
    if !dir.exists() {
        return Ok(Document::new(empty_profile(dir)));
    }
    Document::load(dir).map_err(|e| e.to_string())
}

/// A new profile: one layer, "Main", visible at start.
fn empty_profile(dir: &Path) -> Profile {
    let mut p = Profile {
        dir: dir.to_path_buf(),
        settings: Default::default(),
        layers: Default::default(),
    };
    p.add_layer("Main").expect("valid name");
    p.settings.stack.push("Main".into());
    p
}

/// Identity of a directory (device, inode), where the platform has one.
fn dir_id(dir: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(dir).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        None
    }
}

fn watch(
    dir: &Path,
    tx: std::sync::mpsc::Sender<notify::Result<notify::Event>>,
) -> Option<notify::RecommendedWatcher> {
    let mut w = notify::recommended_watcher(tx).ok()?;
    w.watch(dir, RecursiveMode::Recursive).ok()?;
    Some(w)
}

#[cfg(feature = "screenshot")]
impl EditorApp {
    pub fn select_for_screenshot(
        &mut self,
        layer: Option<String>,
        pos: Option<Pos>,
        test: bool,
        code: Option<String>,
    ) {
        if let Some(l) = layer {
            self.edit_layer = Some(l);
            self.show_edit_layer();
        }
        self.selected = pos;
        if test {
            self.mode = Mode::Test;
        }
        if let Some(name) = code {
            self.open_script(&name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A profile with a counter key at 1,1 of the layer Main.
    fn counter_profile() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::create_dir_all(dir.join("layers")).unwrap();
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(dir.join("deck.toml"), "stack = [\"Main\"]\n").unwrap();
        std::fs::write(
            dir.join("layers/Main.toml"),
            "[buttons.\"1,1\"]\nscript = \"compteur\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("scripts/compteur.luau"),
            "return {\n\
             init = function(key) key.state.n = key.state.n or 0 end,\n\
             press = function(key) key.state.n += 1 end,\n\
             tick = function(key) key.text = tostring(key.state.n) end,\n\
             }\n",
        )
        .unwrap();
        tmp
    }

    /// An editor on `dir`, away from any running daemon.
    fn editor(dir: &Path, sockets: &tempfile::TempDir) -> EditorApp {
        let live = Live::start_at(egui::Context::default(), sockets.path().join("aucun.sock"));
        EditorApp::build(live, None, dir.to_path_buf(), 4, 8)
    }

    /// The text the preview shows on `pos`, once the due ticks have run.
    fn key_text(app: &mut EditorApp, pos: Pos) -> Option<String> {
        app.engine.tick(Instant::now());
        app.engine.appearance(pos).and_then(|a| a.text)
    }

    /// Reloading or opening another profile writes a profile change waiting
    /// for its autosave; it asks first only for unsaved script text, or when
    /// the profile changed on disk meanwhile. Discarding then goes on.
    #[test]
    fn unsaved_changes_are_guarded() {
        let sockets = tempfile::tempdir().unwrap();
        let (a, b) = (counter_profile(), counter_profile());
        let ctx = egui::Context::default();
        let mut app = editor(a.path(), &sockets);
        let white = |app: &mut EditorApp| {
            app.edit("", |p| {
                p.layers.get_mut("Main").unwrap().background = Some(Color::WHITE);
            });
        };
        white(&mut app);
        // A pending change is written, no question.
        app.guard(Pending::Reload, &ctx);
        assert!(app.dialog.is_none());
        assert!(!app.doc.is_dirty());
        let on_disk = Profile::load(a.path()).unwrap();
        assert_eq!(on_disk.layers["Main"].background, Some(Color::WHITE));

        // The profile changed on disk meanwhile: autosave waits, guard asks.
        app.doc.undo();
        app.disk_changed = true;
        for then in [Pending::Reload, Pending::Open(b.path().into())] {
            app.guard(then, &ctx);
            assert!(matches!(app.dialog, Some(Dialog::Unsaved(_))));
            assert!(app.doc.is_dirty());
            assert_eq!(app.dir, a.path());
            // Annuler.
            app.dialog = None;
        }
        app.disk_changed = false;
        assert!(app.flush());

        // Unsaved script text only.
        assert!(!app.doc.is_dirty());
        let profile = app.doc.profile.clone();
        app.scripts.create(&profile, "neuf").unwrap();
        app.after_write();
        app.scripts.set_text("neuf", "-- à moi\n");
        app.guard(Pending::Reload, &ctx);
        assert!(matches!(app.dialog, Some(Dialog::Unsaved(Pending::Reload))));
        // Ouvrir sans enregistrer.
        app.dialog = None;
        app.proceed(Pending::Open(b.path().into()), &ctx);
        assert_eq!(app.dir, b.path());
        assert!(!app.is_dirty());
        // Nothing unsaved: no question.
        app.guard(Pending::Reload, &ctx);
        assert!(app.dialog.is_none());
    }

    /// Another profile starts from fresh scripts: a key of the same layer and
    /// script does not keep the state of the previous profile's key.
    #[test]
    fn opening_a_profile_starts_a_new_preview() {
        let sockets = tempfile::tempdir().unwrap();
        let (a, b) = (counter_profile(), counter_profile());
        let mut app = editor(a.path(), &sockets);
        let pos = Pos::new(0, 0);
        assert_eq!(key_text(&mut app, pos).as_deref(), Some("0"));
        app.press(pos);
        app.release(pos);
        assert_eq!(key_text(&mut app, pos).as_deref(), Some("1"));
        app.open_profile(b.path().into());
        assert_eq!(key_text(&mut app, pos).as_deref(), Some("0"));
    }

    /// Without deckoderd, an `app` key pressed in the preview says what it
    /// would run, and the preview keeps no command waiting.
    #[test]
    fn preview_says_which_command_an_app_key_would_run() {
        let sockets = tempfile::tempdir().unwrap();
        let profile = counter_profile();
        std::fs::write(
            profile.path().join("layers/Main.toml"),
            "[buttons.\"1,1\"]\n\
             action = { type = \"app\", app = \"freecad\", command = \"Std_ViewFitAll\" }\n",
        )
        .unwrap();
        let mut app = editor(profile.path(), &sockets);
        let pos = Pos::new(0, 0);
        app.press(pos);
        app.release(pos);
        let status = app.status.message.text().to_string();
        assert!(
            status.contains("Std_ViewFitAll") && status.contains("freecad"),
            "{status}"
        );
        assert!(app.engine.take_app_invocations().is_empty());
    }

    /// Files dropped on a generated layer are refused before anything is
    /// copied into the profile.
    #[test]
    fn drop_on_a_generated_layer_copies_nothing() {
        let sockets = tempfile::tempdir().unwrap();
        let profile = counter_profile();
        std::fs::write(profile.path().join("layers/Gen.luau"), "return {}\n").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let image = outside.path().join("logo.svg");
        std::fs::write(&image, "<svg/>").unwrap();
        let script = outside.path().join("autre.luau");
        std::fs::write(&script, "return {}\n").unwrap();
        let mut app = editor(profile.path(), &sockets);
        app.edit_layer = Some("Gen".into());
        app.drop_files(vec![image, script], Some(Pos::new(0, 0)));
        assert!(app.status.error, "{}", app.status.message.text());
        assert!(!profile.path().join("icons").exists());
        assert!(!profile.path().join("scripts/autre.luau").exists());
        assert!(!app.doc.is_dirty());
    }

    /// A layer named by a generated layer, or by the default of a script's
    /// parameter of kind `layer`, is referred to; renaming it says what keeps
    /// the old name.
    #[test]
    fn generated_layers_and_defaults_refer_to_layers() {
        let sockets = tempfile::tempdir().unwrap();
        let profile = counter_profile();
        let dir = profile.path();
        std::fs::write(dir.join("layers/Dev.toml"), "").unwrap();
        std::fs::write(
            dir.join("layers/Main.toml"),
            "[buttons.\"1,1\"]\nscript = \"pve\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("scripts/pve.luau"),
            r#"return { button = { params = {
                { name = "calque", kind = "layer", default = "Dev" },
            } } }"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("layers/Gen.luau"),
            r#"return { buttons = {
                [pos(1, 1)] = { action = { type = "layer", op = "show", layer = "Dev" } },
            } }"#,
        )
        .unwrap();
        let mut app = editor(dir, &sockets);
        assert_eq!(app.layers_referring_to("Dev"), ["Gen", "Main"]);
        app.rename_layer("Dev", "Outils").unwrap();
        let b = &app.doc.profile.layers["Main"].buttons[&Pos::new(0, 0)];
        assert_eq!(b.params["calque"].as_str(), Some("Outils"));
        assert!(app.status.error, "{}", app.status.message.text());
        // In the language of the tests, whichever it is.
        for name in ["Gen", "pve"] {
            let quoted = tr!("common.quoted", name = name);
            assert!(
                app.status.message.text().contains(&quoted),
                "{}",
                app.status.message.text()
            );
        }
        assert_eq!(app.edit_layer.as_deref(), Some("Outils"));
    }

    /// Launchers dropped together each get their own free key of the row;
    /// those left without one are refused, nothing is overwritten.
    #[test]
    fn dropped_launchers_get_distinct_keys() {
        let sockets = tempfile::tempdir().unwrap();
        let profile = counter_profile();
        let outside = tempfile::tempdir().unwrap();
        let files: Vec<PathBuf> = (1..=3)
            .map(|i| {
                let f = outside.path().join(format!("app{i}.desktop"));
                std::fs::write(&f, format!("[Desktop Entry]\nExec=app{i}\n")).unwrap();
                f
            })
            .collect();
        let mut app = editor(profile.path(), &sockets);
        app.edit_layer = Some("Main".into());
        app.edit_layer_mut("", |l| {
            l.buttons.insert(Pos::new(0, 6), Button::default());
        });
        app.drop_files(files, Some(Pos::new(0, 5)));
        let buttons = &app.doc.profile.layers["Main"].buttons;
        let program = |c| match &buttons[&Pos::new(0, c)].action {
            Some(deckoder_model::Action::Launch { program, .. }) => program.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(program(5), "app1");
        assert_eq!(buttons[&Pos::new(0, 6)], Button::default());
        assert_eq!(program(7), "app2");
        assert!(app.status.error && app.status.message.text().contains("app3"));
    }

    /// While deckoderd is connected, it alone sends the scripts' requests: the
    /// preview sends none, from `init` on, nor from a tick that a forwarded
    /// press asked for.
    #[test]
    fn previews_connected_to_the_deck_send_nothing() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        let sockets = tempfile::tempdir().unwrap();
        // Only a private directory is trusted.
        std::fs::set_permissions(sockets.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = sockets.path().join("deckoderd.sock");
        let daemon = UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            // Keeps the connections open.
            let mut clients = Vec::new();
            for c in daemon.incoming() {
                clients.push(c);
            }
        });
        let live = Live::start_at(egui::Context::default(), socket);
        let t0 = Instant::now();
        while !live.is_connected() {
            assert!(t0.elapsed() < Duration::from_secs(5), "not connected");
            std::thread::sleep(Duration::from_millis(10));
        }
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        let port = server.local_addr().unwrap().port();
        let profile = counter_profile();
        std::fs::write(
            profile.path().join("scripts/compteur.luau"),
            format!(
                r#"local function ask(key)
                    net.tcp("127.0.0.1", {port}, "", function(key, r)
                        key.state.n = (key.state.n or 0) + 1
                        key.state.e = r.error
                    end)
                end
                return {{
                    init = function(key) ask(key) end,
                    press = function(key) key.state.p = true end,
                    tick = function(key)
                        if key.state.p then key.state.p = false; ask(key) end
                        key.text = (key.state.n or 0) .. " " .. (key.state.e or "")
                    end,
                }}"#
            ),
        )
        .unwrap();
        let mut app = EditorApp::build(live, None, profile.path().to_path_buf(), 4, 8);
        let ctx = egui::Context::default();
        let pos = Pos::new(0, 0);
        app.run_scripts(&ctx);
        app.press(pos);
        app.release(pos);
        for _ in 0..5 {
            app.run_scripts(&ctx);
        }
        assert_eq!(
            app.engine.appearance(pos).and_then(|a| a.text).as_deref(),
            Some(format!("2 {PREVIEW_OFFLINE}").as_str())
        );
        assert!(server.accept().is_err(), "nothing reached the server");
    }

    /// A change made elsewhere is seen right before writing, file by file,
    /// with no time window: nothing is written over it until the user chooses.
    /// « Garder les miennes » writes the editor's version of each file in
    /// conflict; with nothing pending, a change is read at once and clears
    /// the banner.
    #[test]
    fn changes_on_disk_are_checked_before_writing() {
        let sockets = tempfile::tempdir().unwrap();
        let a = counter_profile();
        let main = a.path().join("layers/Main.toml");
        let mut app = editor(a.path(), &sockets);
        app.edit("", |p| {
            p.layers.get_mut("Main").unwrap().background = Some(Color::WHITE);
        });
        let theirs = "# ailleurs\nfill = [\"1,1\"]\n";
        std::fs::write(&main, theirs).unwrap();
        assert!(!app.flush());
        assert!(app.disk_changed);
        assert_eq!(app.conflicts, [PathBuf::from("layers/Main.toml")]);
        assert_eq!(std::fs::read_to_string(&main).unwrap(), theirs);

        // Garder les miennes: written at once.
        assert!(app.keep_mine());
        assert!(!app.disk_changed && !app.doc.is_dirty());
        assert_eq!(Profile::load(a.path()).unwrap(), app.doc.profile);

        // Nothing pending: read again, no banner left.
        app.disk_changed = true;
        std::fs::write(&main, theirs).unwrap();
        assert!(app.check_disk());
        assert!(!app.disk_changed && app.conflicts.is_empty());
        assert_eq!(app.doc.profile, Profile::load(a.path()).unwrap());
        assert!(!app.doc.is_dirty());

        // Back to what the editor knows: nothing to choose either.
        app.edit("", |p| p.settings.stack.clear());
        std::fs::write(a.path().join("deck.toml"), "stack = []\n").unwrap();
        assert!(!app.check_disk() && app.disk_changed);
        std::fs::write(a.path().join("deck.toml"), "stack = [\"Main\"]\n").unwrap();
        assert!(app.check_disk() && !app.disk_changed);
    }

    /// The editor's own writes are not changes from elsewhere: a new script
    /// and an autosave right after it raise no banner.
    #[test]
    fn own_writes_are_known() {
        let sockets = tempfile::tempdir().unwrap();
        let a = counter_profile();
        let mut app = editor(a.path(), &sockets);
        let profile = app.doc.profile.clone();
        app.scripts.create(&profile, "neuf").unwrap();
        app.after_write();
        app.edit("", |p| {
            p.layers.get_mut("Main").unwrap().background = Some(Color::WHITE);
        });
        assert!(app.flush());
        assert!(!app.disk_changed);
        assert!(app.known.diff(&Snapshot::scan(a.path())).is_empty());
    }

    /// Reading the disk again when the profile directory does not exist yet
    /// keeps a new profile, to be written at the first change.
    #[test]
    fn reloading_a_missing_profile_keeps_it_new() {
        let sockets = tempfile::tempdir().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("neuf");
        let mut app = editor(&dir, &sockets);
        app.reload_from_disk();
        assert_eq!(app.doc.profile, empty_profile(&dir));
        app.edit("", |p| p.settings.stack.push("Dev".into()));
        assert!(app.flush());
        assert_eq!(Profile::load(&dir).unwrap(), app.doc.profile);
    }

    /// A change made elsewhere to a file no pending write touches is merged
    /// with the edit in progress, not a conflict; undoing the edit keeps it.
    #[test]
    fn independent_changes_are_merged() {
        let sockets = tempfile::tempdir().unwrap();
        let a = counter_profile();
        let mut app = editor(a.path(), &sockets);
        app.edit("", |p| p.settings.stack.clear());
        let theirs = "[buttons.\"1,1\"]\nscript = \"compteur\"\n[buttons.\"1,2\"]\n";
        std::fs::write(a.path().join("layers/Main.toml"), theirs).unwrap();
        assert!(app.check_disk());
        assert!(!app.disk_changed);
        assert!(app.doc.is_dirty());
        assert_eq!(app.doc.profile.layers["Main"].buttons.len(), 2);
        assert!(app.flush());
        let disk = Profile::load(a.path()).unwrap();
        assert_eq!(disk, app.doc.profile);
        assert!(disk.settings.stack.is_empty());
        // The edit undone: the button added elsewhere stays.
        app.doc.undo();
        assert!(app.flush());
        let disk = Profile::load(a.path()).unwrap();
        assert_eq!(disk.settings.stack, ["Main"]);
        assert_eq!(disk.layers["Main"].buttons.len(), 2);
    }

    /// « Garder les miennes » asks again when another file changed since the
    /// banner showed the list; it writes the whole layer, nothing kept of a
    /// file that does not read, and takes aside a layer file the editor has
    /// no version of.
    #[test]
    fn keeping_mine_checks_the_list_and_writes_whole_files() {
        let sockets = tempfile::tempdir().unwrap();
        let a = counter_profile();
        let main = a.path().join("layers/Main.toml");
        let mut app = editor(a.path(), &sockets);
        app.edit("", |p| {
            p.layers.get_mut("Main").unwrap().background = Some(Color::WHITE);
            p.settings.stack.clear();
        });
        std::fs::write(&main, "[buttons.\"99,99\"]\n").unwrap();
        assert!(!app.check_disk());
        assert_eq!(app.conflicts, [PathBuf::from("layers/Main.toml")]);
        // Changed since: asked again, nothing written.
        std::fs::write(a.path().join("deck.toml"), "stack = [\"Main\", \"X\"]\n").unwrap();
        assert!(!app.keep_mine());
        assert_eq!(app.conflicts.len(), 2);
        assert_eq!(
            std::fs::read_to_string(&main).unwrap(),
            "[buttons.\"99,99\"]\n"
        );
        // An invalid layer added elsewhere.
        std::fs::write(a.path().join("layers/X.toml"), "pas du toml [").unwrap();
        assert!(!app.keep_mine());
        assert!(app.conflicts.contains(&PathBuf::from("layers/X.toml")));
        assert!(app.keep_mine());
        assert!(!app.disk_changed);
        assert_eq!(Profile::load(a.path()).unwrap(), app.doc.profile);
        assert!(!std::fs::read_to_string(&main).unwrap().contains("99,99"));
        assert!(!a.path().join("layers/X.toml").exists());
        assert!(a.path().join("layers/X.toml.bak").exists());
    }

    /// The directory of an open profile gone: reading the disk again keeps
    /// the profile and its history.
    #[test]
    fn reloading_a_vanished_profile_keeps_it() {
        let sockets = tempfile::tempdir().unwrap();
        let a = counter_profile();
        let dir = a.path().join("profil");
        std::fs::rename(a.path().join("layers"), a.path().join("l")).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::rename(a.path().join("l"), dir.join("layers")).unwrap();
        std::fs::rename(a.path().join("deck.toml"), dir.join("deck.toml")).unwrap();
        let mut app = editor(&dir, &sockets);
        app.edit("", |p| p.settings.stack.clear());
        let mine = app.doc.profile.clone();
        std::fs::rename(&dir, a.path().join("ailleurs")).unwrap();
        app.reload_from_disk();
        assert_eq!(app.doc.profile, mine);
        assert!(app.doc.can_undo());
        assert!(app.status.error);
    }

    /// A new generated layer counts as saved with its generator: undoing its
    /// creation takes the file aside.
    #[test]
    fn undone_new_generated_layer_takes_its_generator_aside() {
        let sockets = tempfile::tempdir().unwrap();
        let a = counter_profile();
        let mut app = editor(a.path(), &sockets);
        let mut p = app.doc.profile.clone();
        p.add_layer("Gen").unwrap();
        p.layers.get_mut("Gen").unwrap().generated = true;
        let script = code::layer_script("Gen");
        app.scripts.open(&p, &script).unwrap();
        app.scripts.write_new_file(&p, &script).unwrap();
        app.after_write();
        app.edit("", |prof| *prof = p);
        app.doc.adopt_generated("Gen");
        assert!(a.path().join("layers/Gen.luau").exists());
        app.doc.undo();
        assert!(app.flush());
        assert!(!a.path().join("layers/Gen.luau").exists());
        assert!(a.path().join("layers/Gen.luau.bak").exists());
        assert_eq!(Profile::load(a.path()).unwrap(), app.doc.profile);
        assert!(!app.disk_changed);
    }

    /// A profile that did not read at opening is read whole once repaired:
    /// the stand-in document never reaches the disk.
    #[test]
    fn repaired_profile_is_read_whole() {
        let sockets = tempfile::tempdir().unwrap();
        let a = counter_profile();
        let bad = a.path().join("layers/Autre.toml");
        std::fs::write(&bad, "pas du toml [").unwrap();
        let mut app = editor(a.path(), &sockets);
        assert!(app.blocked.is_some());
        std::fs::write(&bad, "").unwrap();
        assert!(app.check_disk());
        assert!(app.blocked.is_none());
        assert_eq!(app.doc.profile, Profile::load(a.path()).unwrap());
        app.edit("", |p| p.settings.stack.clear());
        assert!(app.flush());
        let disk = Profile::load(a.path()).unwrap();
        assert_eq!(disk.layers["Main"].buttons.len(), 1);

        // Through « Relire le disque » too: nothing of the stand-in to undo.
        std::fs::write(&bad, "pas du toml [").unwrap();
        let mut app = editor(a.path(), &sockets);
        std::fs::write(&bad, "").unwrap();
        app.reload_from_disk();
        assert!(app.blocked.is_none() && !app.doc.can_undo());
        assert_eq!(app.doc.profile, Profile::load(a.path()).unwrap());
    }

    /// « Garder les miennes » writes the editor's version onto the text it
    /// last read: comments and unknown keys stay.
    /// Errors of the save are no files in conflict: a retry never writes a
    /// renamed layer over an empty base.
    #[test]
    fn failed_keep_lists_only_the_conflicts() {
        let sockets = tempfile::tempdir().unwrap();
        let a = counter_profile();
        let main = a.path().join("layers/Main.toml");
        std::fs::write(
            &main,
            "# à garder\nperso = 1\n[buttons.\"1,1\"]\nscript = \"compteur\"\n",
        )
        .unwrap();
        let mut app = editor(a.path(), &sockets);
        let p = app.doc.profile.clone();
        app.scripts.open(&p, "compteur").unwrap();
        app.scripts.set_text("compteur", "-- à moi\nreturn {}\n");
        app.rename_layer("Main", "Autre").unwrap();
        std::fs::write(
            a.path().join("scripts/compteur.luau"),
            "-- autre\nreturn {}\n",
        )
        .unwrap();
        assert!(!app.check_disk());
        let layers = a.path().join("layers");
        let mode = |m| <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(m);
        std::fs::set_permissions(&layers, mode(0o555)).unwrap();
        assert!(!app.keep_mine());
        assert!(!app.keep_mine());
        assert!(
            !app.conflicts.iter().any(|p| p.ends_with("Autre.toml")),
            "{:?}",
            app.conflicts
        );
        std::fs::set_permissions(&layers, mode(0o755)).unwrap();
        assert!(app.keep_mine());
        let text = std::fs::read_to_string(layers.join("Autre.toml")).unwrap();
        assert!(
            text.contains("# à garder") && text.contains("perso = 1"),
            "{text}"
        );
    }

    /// Another directory under the profile's name is watched in its turn,
    /// even with nothing changed in it.
    #[test]
    fn replaced_directory_is_watched() {
        let sockets = tempfile::tempdir().unwrap();
        let a = counter_profile();
        let mut app = editor(a.path(), &sockets);
        let old = a.path().with_extension("ancien");
        std::fs::rename(a.path(), &old).unwrap();
        copy_dir(&old, a.path());
        assert_ne!(app.watched, dir_id(a.path()));
        app.check_disk();
        assert_eq!(app.watched, dir_id(a.path()));
        assert!(app._watcher.is_some());
        std::fs::remove_dir_all(&old).unwrap();
    }

    fn copy_dir(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            let dest = to.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                copy_dir(&e.path(), &dest);
            } else {
                std::fs::copy(e.path(), dest).unwrap();
            }
        }
    }

    #[test]
    fn keeping_mine_keeps_comments() {
        let sockets = tempfile::tempdir().unwrap();
        let a = counter_profile();
        let main = a.path().join("layers/Main.toml");
        std::fs::write(
            &main,
            "# à garder\nperso = 1\n[buttons.\"1,1\"]\nscript = \"compteur\"\n",
        )
        .unwrap();
        let mut app = editor(a.path(), &sockets);
        app.edit("", |p| {
            p.layers.get_mut("Main").unwrap().background = Some(Color::WHITE);
        });
        std::fs::write(
            &main,
            "# à garder\nperso = 1\n[buttons.\"1,1\"]\nscript = \"compteur\"\n[buttons.\"1,2\"]\n",
        )
        .unwrap();
        assert!(!app.check_disk());
        assert!(app.keep_mine());
        let text = std::fs::read_to_string(&main).unwrap();
        assert!(
            text.contains("# à garder") && text.contains("perso = 1"),
            "{text}"
        );
        assert!(!text.contains("1,2"), "{text}");
        assert_eq!(Profile::load(a.path()).unwrap(), app.doc.profile);
        assert!(!app.save_failed);

        // A failed attempt keeps the base: the retry still keeps comments.
        let theirs = "# autre\n[buttons.\"1,1\"]\nscript = \"compteur\"\n";
        app.edit("", |p| {
            p.layers.get_mut("Main").unwrap().background = None;
        });
        std::fs::write(&main, theirs).unwrap();
        assert!(!app.check_disk());
        let layers = a.path().join("layers");
        let mode = |m| <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(m);
        std::fs::set_permissions(&layers, mode(0o555)).unwrap();
        assert!(!app.keep_mine());
        std::fs::set_permissions(&layers, mode(0o755)).unwrap();
        assert!(app.disk_changed);
        assert!(app.keep_mine());
        let text = std::fs::read_to_string(&main).unwrap();
        assert!(
            text.contains("# à garder") && !text.contains("# autre"),
            "{text}"
        );
    }

    /// The watcher finds the directory of an open profile gone: nothing is
    /// merged, the history stays.
    #[test]
    fn vanished_directory_is_not_merged() {
        let sockets = tempfile::tempdir().unwrap();
        let a = counter_profile();
        let dir = a.path().join("profil");
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["layers", "scripts", "deck.toml"] {
            std::fs::rename(a.path().join(f), dir.join(f)).unwrap();
        }
        let mut app = editor(&dir, &sockets);
        app.edit("", |p| p.add_layer("Neuf").unwrap());
        let mine = app.doc.profile.clone();
        std::fs::rename(&dir, a.path().join("ailleurs")).unwrap();
        assert!(!app.check_disk());
        assert!(app.disk_changed);
        assert_eq!(app.doc.profile, mine);
        app.doc.undo();
        assert!(app.doc.profile.layers.contains_key("Main"));
    }
}
