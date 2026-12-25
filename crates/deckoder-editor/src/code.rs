//! Scripts in the editor: unsaved text, the code panel, the inspector section.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use deckoder_engine::ScriptError;
use deckoder_model::{Button, LAYERS_DIR, Profile, SCRIPT_EXT, SCRIPTS_DIR, valid_layer_name};
use deckoder_script::{ButtonType, ParamKind, ParamSpec};
use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, RichText, TextEdit, Ui};

use crate::widgets::TextMenu;

/// Name under which the generator of layer `layer` is opened: `layers/<layer>`.
pub fn layer_script(layer: &str) -> String {
    format!("{LAYERS_DIR}/{layer}")
}

/// File of a script: `scripts/<name>.luau`, or `layers/<layer>.luau` for a
/// layer generator. The name is checked as the engine checks it: a simple file
/// name, so that the path stays in the directory of its kind. On disk, neither
/// that directory nor the file may be a symbolic link (see [`confined`]).
pub fn script_file(profile: &Profile, name: &str) -> Result<PathBuf, String> {
    let path = match name.strip_prefix(&format!("{LAYERS_DIR}/")) {
        Some(layer) if valid_layer_name(layer) => profile.layer_script_path(layer),
        None if valid_layer_name(name) => profile.script_path(name),
        _ => return Err(format!("nom de script invalide : « {name} »")),
    };
    confined(&profile.dir, &path).map_err(|e| format!("{} : {e}", script_display(name)))?;
    Ok(path)
}

/// Checks that `path`, a file of the directory `<root>/<kind>` of a profile,
/// is reached without any symbolic link inside the profile: neither the
/// directory nor the file may be one. An imported profile could hold links
/// that lead out of it, or give one file two names (two buffers, two
/// backups); the editor refuses them all. The profile itself may be reached
/// through links. What does not exist yet is accepted: the editor creates it
/// there, as a plain directory or file.
pub(crate) fn confined(root: &Path, path: &Path) -> Result<(), String> {
    let shown = confined_dir(root, path)?;
    let link = |p: &Path| format!("lien symbolique refusé : {}", p.display());
    match kind_of(path)? {
        None => Ok(()),
        Some(t) if t.is_symlink() => Err(link(&shown)),
        Some(t) if !t.is_file() => Err(format!("{} n'est pas un fichier", shown.display())),
        Some(_) => Ok(()),
    }
}

/// Like [`confined`], for the directory of `path` only: `path` itself may be
/// a link, to be removed or made, never followed. Returns `path` as shown,
/// relative to the profile.
pub(crate) fn confined_dir(root: &Path, path: &Path) -> Result<PathBuf, String> {
    let (Some(dir), Some(file)) = (path.parent(), path.file_name()) else {
        return Err(format!("{} : chemin invalide", path.display()));
    };
    let Some(kind) = dir.file_name().filter(|_| dir.parent() == Some(root)) else {
        return Err(format!("{} : hors du profil", path.display()));
    };
    let shown = Path::new(kind).join(file);
    let link = |p: &Path| format!("lien symbolique refusé : {}", p.display());
    match kind_of(dir)? {
        None => return Ok(shown),
        Some(t) if t.is_symlink() => return Err(link(Path::new(kind))),
        Some(t) if !t.is_dir() => {
            return Err(format!(
                "{} n'est pas un dossier",
                Path::new(kind).display()
            ));
        }
        Some(_) => {}
    }
    let canonical = |p: &Path| {
        p.canonicalize()
            .map_err(|e| format!("{} : {e}", p.display()))
    };
    if canonical(dir)? != canonical(root)?.join(kind) {
        return Err(format!("{} : hors du profil", Path::new(kind).display()));
    }
    Ok(shown)
}

/// What `p` itself is, links not followed; `None` if nothing is there.
fn kind_of(p: &Path) -> Result<Option<std::fs::FileType>, String> {
    match std::fs::symlink_metadata(p) {
        Ok(m) => Ok(Some(m.file_type())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{} : {e}", p.display())),
    }
}

/// The file, relative to the profile, as error messages name it.
pub fn script_display(name: &str) -> String {
    if name.starts_with(&format!("{LAYERS_DIR}/")) {
        format!("{name}.{SCRIPT_EXT}")
    } else {
        format!("{SCRIPTS_DIR}/{name}.{SCRIPT_EXT}")
    }
}

/// The scripts opened in the editor, with their unsaved text.
#[derive(Default)]
pub struct Scripts {
    buffers: BTreeMap<String, Buffer>,
    /// Script shown in the code panel.
    pub open: Option<String>,
    /// Button types by script, with the source they were read from.
    types: HashMap<String, (String, Option<ButtonType>)>,
    /// Files written since last asked (see [`Scripts::take_written`]).
    written: Vec<std::path::PathBuf>,
}

struct Buffer {
    text: String,
    /// Text on disk; `None` for a script not written yet.
    saved: Option<String>,
    /// Why the file could not be read: the buffer is shown, never written.
    error: Option<String>,
}

impl Buffer {
    fn read(path: &std::path::Path, name: &str) -> Buffer {
        match std::fs::read_to_string(path) {
            Ok(text) => Buffer {
                saved: Some(text.clone()),
                text,
                error: None,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Buffer {
                text: if name.starts_with(&format!("{LAYERS_DIR}/")) {
                    LAYER_TEMPLATE.to_owned()
                } else {
                    template(name)
                },
                saved: None,
                error: None,
            },
            Err(e) => Buffer {
                text: String::new(),
                saved: None,
                error: Some(format!("{} : {e}", script_display(name))),
            },
        }
    }

    fn is_dirty(&self) -> bool {
        self.error.is_none() && self.saved.as_ref() != Some(&self.text)
    }
}

impl Scripts {
    /// Shows `name` in the code panel, reading it from the profile if needed. A
    /// missing file opens as a new script; a file that cannot be read shows its
    /// error, and is never written.
    pub fn open(&mut self, profile: &Profile, name: &str) -> Result<(), String> {
        let path = script_file(profile, name)?;
        if self.buffers.get(name).is_none_or(|b| b.error.is_some()) {
            self.buffers
                .insert(name.to_owned(), Buffer::read(&path, name));
        }
        self.open = Some(name.to_owned());
        Ok(())
    }

    /// A new script from the template, opened in the code panel.
    pub fn create(&mut self, profile: &Profile, name: &str) -> Result<(), String> {
        if !valid_layer_name(name) || name.contains('.') {
            return Err("nom invalide : lettres, chiffres, tirets".into());
        }
        if self.buffers.contains_key(name) || script_file(profile, name)?.exists() {
            return Err(format!("le script « {name} » existe déjà"));
        }
        self.open(profile, name)?;
        let made = self.write_new_file(profile, name);
        if made.is_err() {
            // Nothing is left of the attempt: it can be made again.
            self.buffers.remove(name);
            if self.open.as_deref() == Some(name) {
                self.open = None;
            }
        }
        made
    }

    /// Writes the text of the buffer `name` now, whatever else is unsaved.
    pub fn save_one(&mut self, profile: &Profile, name: &str) -> Result<(), String> {
        let path = script_file(profile, name)?;
        let b = self
            .buffers
            .get_mut(name)
            .ok_or_else(|| format!("{} n'est pas ouvert", script_display(name)))?;
        if let Some(e) = &b.error {
            return Err(e.clone());
        }
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(path.parent().expect("script path has a parent"))?;
            deckoder_model::write_atomic(&path, b.text.as_bytes())
        };
        let done = write().map_err(|e| format!("{} : {e}", script_display(name)));
        if done.is_ok() {
            b.saved = Some(b.text.clone());
        }
        self.written.push(path);
        done
    }

    /// Writes the text of `name`, a script opened but not on disk yet, so that
    /// what refers to it (a key, the start-up stack) finds a valid file at
    /// once. Never over an existing file.
    pub fn write_new_file(&mut self, profile: &Profile, name: &str) -> Result<(), String> {
        use std::io::Write;
        let path = script_file(profile, name)?;
        let b = self
            .buffers
            .get_mut(name)
            .ok_or_else(|| format!("{} n'est pas ouvert", script_display(name)))?;
        if let Some(e) = &b.error {
            return Err(e.clone());
        }
        // On disk already, as the buffer read it.
        if std::fs::symlink_metadata(&path).is_ok() {
            return Ok(());
        }
        // The last saved text, or the template: a draft kept from before is
        // published by Ctrl+S only.
        let text = b.saved.clone().unwrap_or_else(|| {
            if name.starts_with(&format!("{LAYERS_DIR}/")) {
                LAYER_TEMPLATE.to_owned()
            } else {
                template(name)
            }
        });
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(path.parent().expect("script path has a parent"))?;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            // A file only partly written is not left behind.
            f.write_all(text.as_bytes())
                .and_then(|()| f.sync_all())
                .inspect_err(|_| {
                    let _ = std::fs::remove_file(&path);
                })
        };
        let done = write().map_err(|e| format!("{} : {e}", script_display(name)));
        self.written.push(path.clone());
        done?;
        if let Some(b) = self.buffers.get_mut(name) {
            b.saved = Some(text);
        }
        Ok(())
    }

    /// The files written since the last call, even by a save that failed
    /// half-way.
    pub fn take_written(&mut self) -> Vec<std::path::PathBuf> {
        std::mem::take(&mut self.written)
    }

    /// Names of the scripts with unsaved text.
    pub fn dirty_names(&self) -> Vec<String> {
        self.buffers
            .iter()
            .filter(|(_, b)| b.is_dirty())
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// Unsaved texts of the layer generators, by layer name: what saving
    /// keeps aside when their layer is no longer generated.
    pub fn generator_texts(&self) -> HashMap<String, String> {
        self.buffers
            .iter()
            .filter(|(_, b)| b.is_dirty())
            .filter_map(|(n, b)| {
                let layer = n.strip_prefix(&format!("{LAYERS_DIR}/"))?;
                Some((layer.to_owned(), b.text.clone()))
            })
            .collect()
    }

    /// Unsaved texts, to run in the preview instead of the files.
    pub fn sources(&self) -> HashMap<String, String> {
        self.buffers
            .iter()
            .filter(|(_, b)| b.is_dirty())
            .map(|(n, b)| (n.clone(), b.text.clone()))
            .collect()
    }

    pub fn is_dirty(&self) -> bool {
        self.buffers.values().any(Buffer::is_dirty)
    }

    /// Names of the button scripts opened (not the layer generators).
    pub fn names(&self) -> impl Iterator<Item = &String> {
        self.buffers.keys().filter(|n| !n.contains('/'))
    }

    /// The text of a script: unsaved, or on disk.
    fn source(&self, profile: &Profile, name: &str) -> Option<String> {
        match self.buffers.get(name) {
            Some(b) => b.error.is_none().then(|| b.text.clone()),
            None => std::fs::read_to_string(script_file(profile, name).ok()?).ok(),
        }
    }

    /// The button type `name` declares (`button = { … }`), if any. Read again
    /// only when the text changes.
    pub fn button_type(&mut self, profile: &Profile, name: &str) -> Option<ButtonType> {
        let source = self.source(profile, name)?;
        if let Some((s, t)) = self.types.get(name)
            && *s == source
        {
            return t.clone();
        }
        let t = deckoder_script::describe(name, &source).ok().flatten();
        self.types.insert(name.to_owned(), (source, t.clone()));
        t
    }

    /// Drops the buffers of generators whose layer is no longer generated,
    /// once the profile is saved: their text was kept aside by that save.
    pub fn forget_left_generators(&mut self, profile: &Profile) {
        self.buffers.retain(
            |name, _| match name.strip_prefix(&format!("{LAYERS_DIR}/")) {
                Some(layer) => profile.layers.get(layer).is_some_and(|l| l.generated),
                None => true,
            },
        );
        if self
            .open
            .as_ref()
            .is_some_and(|n| !self.buffers.contains_key(n))
        {
            self.open = None;
        }
    }

    /// Writes the changed scripts; returns how many. The generator of a layer
    /// that is not generated in `profile` (converted to a written layer,
    /// deleted, or whose creation was undone) is dropped, not written: its file
    /// would sit next to the layer's own, or bring a deleted layer back. Its
    /// unsaved text was kept aside by [`crate::doc::Document::save`] first.
    pub fn save(&mut self, profile: &Profile) -> std::io::Result<usize> {
        self.forget_left_generators(profile);
        let mut n = 0;
        for (name, b) in &mut self.buffers {
            if !b.is_dirty() {
                continue;
            }
            let path = script_file(profile, name)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
            std::fs::create_dir_all(path.parent().expect("script path has a parent"))?;
            self.written.push(path.clone());
            deckoder_model::write_atomic(&path, b.text.as_bytes())?;
            b.saved = Some(b.text.clone());
            n += 1;
        }
        Ok(n)
    }

    /// Types `text` in the open buffer `name`, as the code panel would.
    #[cfg(test)]
    pub(crate) fn set_text(&mut self, name: &str, text: &str) {
        self.buffers.get_mut(name).expect("buffer opened").text = text.into();
    }

    /// Takes the files as they are on disk, dropping unsaved text.
    pub fn discard_changes(&mut self, profile: &Profile) {
        self.buffers.retain(|name, b| {
            match script_file(profile, name).map(std::fs::read_to_string) {
                Ok(Ok(text)) => {
                    b.saved = Some(text.clone());
                    b.text = text;
                    b.error = None;
                    true
                }
                _ => false,
            }
        });
        if self
            .open
            .as_ref()
            .is_some_and(|n| !self.buffers.contains_key(n))
        {
            self.open = None;
        }
    }

    /// Follows files changed on disk, for the scripts without unsaved text.
    pub fn refresh_from_disk(&mut self, profile: &Profile) {
        // A script without unsaved text that is gone is closed: its old
        // text would come back with the next Ctrl+S. One that no longer
        // reads shows why, and is never written.
        self.buffers.retain(|name, b| {
            if b.is_dirty() {
                return true;
            }
            match script_file(profile, name).map(std::fs::read_to_string) {
                Ok(Ok(text)) => {
                    b.saved = Some(text.clone());
                    b.text = text;
                    b.error = None;
                    true
                }
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => false,
                Ok(Err(e)) => {
                    b.error = Some(format!("{} : {e}", script_display(name)));
                    true
                }
                Err(_) => true,
            }
        });
        if self
            .open
            .as_ref()
            .is_some_and(|n| !self.buffers.contains_key(n))
        {
            self.open = None;
        }
    }
}

const LAYER_HELP: &str = r##"return {
  fill = { "2,1-3,8" },     -- cases couvertes
  background = "#101820",   -- fond des cases
  focus = { "kate" },       -- applications liées
  context = { edit = true },-- état de l'appli
  buttons = {
    [pos(2, 1)] = {
      text = "…", icon = "…",
      action = { type = "keys",
                 keys = "ctrl+c" },
      script = "horloge",
      params = { … },
    },
  },
}
Le script tourne au chargement
du profil, et à chaque frappe
dans l'éditeur.

pos(ligne, col) → "ligne,col"
layer.name  layer.rows  layer.cols
fs.list("dossier")  noms triés
fs.exists("chemin")
(relatifs au profil)
print(…) → journal du démon"##;

/// Text of a new layer generator.
pub(crate) const LAYER_TEMPLATE: &str = r#"-- Calque généré : ce script décrit les touches du calque.
-- pos(ligne, colonne) donne la clé "ligne,colonne" ; layer.rows, layer.cols ;
-- fs.list("dossier") liste un dossier du profil.

local buttons = {}
for c = 1, layer.cols do
    buttons[pos(2, c)] = {
        text = tostring(c),
        action = { type = "type", text = tostring(c % 10) },
    }
end

return {
    fill = { "2,1-2," .. layer.cols },
    buttons = buttons,
}
"#;

/// Text of a new script.
pub fn template(name: &str) -> String {
    // The name, in a comment and in a Luau string.
    let comment = name.replace(['\n', '\r'], " ");
    let quoted = name
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    format!(
        r#"-- {comment} : décrivez ici ce que fait la touche.
-- Ctrl+S enregistre ; deckoderd recharge le script aussitôt.

return {{
    -- Secondes entre deux appels de tick (retirez la ligne si inutile).
    every = 1,

    init = function(key)
        key.state.n = key.state.n or 0
    end,

    press = function(key)
        key.state.n += 1
    end,

    -- Dessine la touche : après init, chaque appui et toutes les `every` secondes.
    tick = function(key, dt)
        key.text = "{quoted}\n" .. key.state.n
        key.text_position = "center"
    end,
}}
"#
    )
}

const HELP: &str = r#"return {
  every = 1,   -- secondes entre deux tick
  every_hidden = false, -- touche cachée
  init = function(key) end,
  tick = function(key, dt) end,
  press = function(key) end,
  release = function(key) end,
}
tick dessine la touche : après init,
chaque appui, un changement de calque
et toutes les `every` secondes.

key.text  key.icon  key.background
key.text_color  key.text_size
key.icon_scale  key.bold
key.text_position  top|center|bottom
key.every   propre à la touche (nil : stop)
key.every_hidden  cachée (false : pause)
key.state   gardé quand le script change
key.params  params du bouton
key.pos  key.layer

deck.show(c)  deck.hide(c)  deck.toggle(c)
deck.back_to(c)   deck.visible(c)
deck.launch(prog, {args…})
deck.open(url, {navigateur…}?)
deck.now()
deck.keys("ctrl+c")  deck.type("txt{Entrée}")
deck.volume(dev?) → niveau, coupé
deck.set_volume("+5%", dev?)
deck.window() → class, title…
net.http(url, opts?, fn(key, r))
  r.status r.body r.headers r.error
net.tcp(hôte, port, txt, fn(key, r))
net.connect(hôte, port, fn(key, r))
  r.error  (nil = OK)
net.json_decode(txt)  json_encode(t)
print(…)          écrit dans la console
os.date("*t")  string.format  math…"#;

/// What the code panel asks the app for.
pub enum CodeAction {
    None,
    Save,
    Close,
}

/// The editor of the open script, with its errors, console and API summary.
pub fn code_panel(
    ui: &mut Ui,
    scripts: &mut Scripts,
    errors: &[ScriptError],
    log: &[String],
) -> CodeAction {
    let Some(name) = scripts.open.clone() else {
        return CodeAction::None;
    };
    let Some(buffer) = scripts.buffers.get_mut(&name) else {
        scripts.open = None;
        return CodeAction::None;
    };
    let mut action = CodeAction::None;
    ui.horizontal(|ui| {
        ui.label(RichText::new(script_display(&name)).strong());
        if buffer.error.is_some() {
            ui.label(RichText::new("● illisible").color(Color32::from_rgb(240, 90, 90)));
        } else if buffer.saved.is_none() {
            ui.label(RichText::new("● nouveau").color(Color32::from_rgb(255, 196, 60)));
        } else if buffer.is_dirty() {
            ui.label(RichText::new("● non enregistré").color(Color32::from_rgb(255, 196, 60)));
        }
        ui.label(
            RichText::new("l'aperçu exécute le texte en cours de frappe")
                .weak()
                .small(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Fermer").clicked() {
                action = CodeAction::Close;
            }
            if ui
                .add_enabled(
                    buffer.is_dirty(),
                    egui::Button::new("Enregistrer").shortcut_text("Ctrl+S"),
                )
                .clicked()
            {
                action = CodeAction::Save;
            }
        });
    });

    if let Some(e) = &buffer.error {
        ui.colored_label(Color32::from_rgb(240, 90, 90), e);
        ui.label(
            RichText::new("Le fichier ne peut pas être lu ici : l'éditeur ne l'écrira pas.").weak(),
        );
        return action;
    }

    let mine: Vec<&ScriptError> = errors.iter().filter(|e| e.script == name).collect();
    let mut error_lines = Vec::new();
    for e in &mine {
        let marker = format!("{}:", script_display(&name));
        if let Some(rest) = e.message.split(&marker).nth(1)
            && let Some(n) = rest.split(':').next().and_then(|n| n.parse::<usize>().ok())
        {
            error_lines.push(n);
        }
        let place = match &e.key {
            Some((layer, pos)) => format!("{layer} {pos} : "),
            None => String::new(),
        };
        ui.colored_label(
            Color32::from_rgb(240, 90, 90),
            format!("{place}{}", e.message),
        );
    }

    egui::Panel::right("code-side")
        .resizable(true)
        .default_size(360.0)
        .show(ui, |ui| {
            egui::CollapsingHeader::new("Console")
                .default_open(true)
                .show(ui, |ui| {
                    let prefix = format!("[{name}] ");
                    let lines: Vec<&str> =
                        log.iter().filter_map(|l| l.strip_prefix(&prefix)).collect();
                    egui::ScrollArea::vertical()
                        .id_salt("console")
                        .max_height(120.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            if lines.is_empty() {
                                ui.label(RichText::new("print(…) écrit ici").weak());
                            }
                            for l in lines {
                                ui.label(RichText::new(l).monospace());
                            }
                        });
                });
            egui::CollapsingHeader::new("Aide")
                .default_open(true)
                .show(ui, |ui| {
                    egui::ScrollArea::both().id_salt("help").show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(if name.contains('/') { LAYER_HELP } else { HELP })
                                    .monospace()
                                    .size(11.5),
                            )
                            .extend(),
                        );
                    });
                });
        });

    egui::ScrollArea::vertical()
        .id_salt(("code", &name))
        .auto_shrink(false)
        .show(ui, |ui| {
            let base = ui.visuals().text_color();
            let mut layouter = |ui: &Ui, buf: &dyn egui::TextBuffer, wrap: f32| {
                let mut job = highlight(buf.as_str(), base, &error_lines);
                job.wrap.max_width = wrap;
                ui.fonts_mut(|f| f.layout_job(job))
            };
            ui.add(
                TextEdit::multiline(&mut buffer.text)
                    .id_salt(("code-text", &name))
                    .code_editor()
                    .desired_width(ui.available_width())
                    .min_size(ui.available_size())
                    .layouter(&mut layouter),
            )
            .text_menu();
        });
    action
}

/// What the inspector's script section asks the app for.
pub enum ScriptUi {
    None,
    Open(String),
    New,
}

/// Script choice and parameters of a button; `key` names the button (layer and
/// position), whose secret fields start blank.
#[allow(clippy::too_many_arguments)]
pub fn script_section(
    ui: &mut Ui,
    key: &str,
    button: &mut Button,
    names: &[String],
    btype: Option<&ButtonType>,
    layers: &[String],
    errors: &[&ScriptError],
    new_param: &mut String,
) -> ScriptUi {
    let mut out = ScriptUi::None;
    ui.horizontal(|ui| {
        ui.add_sized([96.0, 18.0], egui::Label::new("Script"));
        egui::ComboBox::from_id_salt("script-name")
            .selected_text(button.script.as_deref().unwrap_or("aucun"))
            .width(150.0)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut button.script, None, "aucun");
                for n in names {
                    ui.selectable_value(&mut button.script, Some(n.clone()), n);
                }
            });
        if ui.button("Nouveau…").clicked() {
            out = ScriptUi::New;
        }
    });
    let Some(script) = button.script.clone() else {
        ui.label(
            RichText::new("Un script Luau anime la touche : horloge, compteur, état d'un calque…")
                .weak(),
        );
        return out;
    };
    if ui.button("Modifier le code").clicked() {
        out = ScriptUi::Open(script.clone());
    }
    for e in errors {
        ui.colored_label(Color32::from_rgb(240, 90, 90), &e.message);
    }

    if let Some(t) = btype {
        ui.add_space(4.0);
        let title = if t.label.is_empty() {
            script.as_str()
        } else {
            &t.label
        };
        ui.label(RichText::new(title).strong().color(crate::app::ACCENT));
        if !t.description.is_empty() {
            ui.label(RichText::new(&t.description).weak());
        }
        for spec in &t.params {
            param_field(ui, key, &mut button.params, spec, layers);
        }
    }

    ui.add_space(4.0);
    let typed = |k: &str| btype.is_some_and(|t| t.params.iter().any(|p| p.name == k));
    ui.label(
        RichText::new(if btype.is_some() {
            "Autres paramètres"
        } else {
            "Paramètres (key.params)"
        })
        .strong(),
    );
    let mut remove = None;
    let entries: Vec<(String, toml::Value)> = button
        .params
        .iter()
        .filter(|(k, _)| !typed(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (k, v) in entries {
        ui.horizontal(|ui| {
            ui.add_sized([96.0, 18.0], egui::Label::new(&k));
            // Right to left: the field takes exactly what the button leaves.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("×").clicked() {
                    remove = Some(k.clone());
                }
                let mut text = value_text(&v);
                if ui
                    .add(TextEdit::singleline(&mut text).desired_width(ui.available_width()))
                    .text_menu()
                    .on_hover_text("Nombre, true/false, ou texte")
                    .changed()
                {
                    button.params.insert(k.clone(), parse_value(&text));
                }
            });
        });
    }
    if let Some(k) = remove {
        button.params.remove(&k);
    }
    ui.horizontal(|ui| {
        ui.add_sized([96.0, 18.0], egui::Label::new(""));
        ui.add(
            TextEdit::singleline(new_param)
                .hint_text("nom")
                .desired_width(110.0),
        )
        .text_menu();
        let name = new_param.trim().to_owned();
        if ui
            .add_enabled(
                !name.is_empty() && !button.params.contains_key(&name),
                egui::Button::new("Ajouter"),
            )
            .clicked()
        {
            button
                .params
                .insert(name, toml::Value::String(String::new()));
            new_param.clear();
        }
    });
    out
}

/// One parameter of a button type, with the widget its kind calls for. An
/// empty optional field removes the parameter (its default applies).
fn param_field(
    ui: &mut Ui,
    key: &str,
    params: &mut BTreeMap<String, toml::Value>,
    spec: &ParamSpec,
    layers: &[String],
) {
    let missing = spec.required() && !params.contains_key(&spec.name);
    ui.horizontal(|ui| {
        let label = ui.add_sized([96.0, 18.0], egui::Label::new(spec.label()));
        let mut tip = format!("key.params.{} ({})", spec.name, spec.kind.name());
        if !spec.help.is_empty() {
            tip = format!("{}\n{tip}", spec.help);
        }
        label.on_hover_text(tip);
        let current = params.get(&spec.name).cloned();
        let default_text = spec.default.as_ref().map(value_text).unwrap_or_default();
        match spec.kind {
            ParamKind::Bool => {
                let mut on = current
                    .as_ref()
                    .or(spec.default.as_ref())
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false);
                if ui.checkbox(&mut on, "").changed() {
                    params.insert(spec.name.clone(), toml::Value::Boolean(on));
                }
                reset_button(ui, params, spec);
                clear_button(ui, params, spec);
            }
            ParamKind::Number => {
                let as_f64 = |v: &toml::Value| v.as_float().or(v.as_integer().map(|i| i as f64));
                let integer = current
                    .as_ref()
                    .or(spec.default.as_ref())
                    .is_some_and(toml::Value::is_integer);
                let mut n = current
                    .as_ref()
                    .or(spec.default.as_ref())
                    .and_then(as_f64)
                    .unwrap_or(0.0);
                let speed = if integer { 1.0 } else { 0.01 };
                if ui.add(egui::DragValue::new(&mut n).speed(speed)).changed() {
                    let v = if integer {
                        toml::Value::Integer(n.round() as i64)
                    } else {
                        toml::Value::Float(n)
                    };
                    params.insert(spec.name.clone(), v);
                }
                reset_button(ui, params, spec);
                clear_button(ui, params, spec);
            }
            ParamKind::Secret => {
                let mut name = current
                    .as_ref()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default();
                if ui
                    .add(
                        TextEdit::singleline(&mut name)
                            .hint_text("nom du secret, ex. pve")
                            .desired_width(ui.available_width()),
                    )
                    .text_menu()
                    .on_hover_text(
                        "Le profil ne garde que ce nom ; la valeur est dans le trousseau \
                         (KWallet), et plusieurs touches peuvent partager le même secret.",
                    )
                    .changed()
                {
                    if name.is_empty() && !spec.required() {
                        params.remove(&spec.name);
                    } else {
                        params.insert(spec.name.clone(), toml::Value::String(name));
                    }
                }
            }
            ParamKind::Layer => {
                let mut v = current
                    .as_ref()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default();
                let before = v.clone();
                // No layer: the default, or nothing for an optional parameter.
                let unset = if default_text.is_empty() {
                    "aucun"
                } else {
                    default_text.as_str()
                };
                egui::ComboBox::from_id_salt(("param-layer", &spec.name))
                    .selected_text(if v.is_empty() { unset } else { v.as_str() })
                    .width(150.0)
                    .show_ui(ui, |ui| {
                        if !spec.required() {
                            ui.selectable_value(&mut v, String::new(), unset);
                        }
                        for l in layers {
                            ui.selectable_value(&mut v, l.clone(), l);
                        }
                    });
                if v != before {
                    if v.is_empty() {
                        params.remove(&spec.name);
                    } else {
                        params.insert(spec.name.clone(), toml::Value::String(v));
                    }
                }
            }
            _ => {
                let mut text = current.as_ref().map(value_text).unwrap_or_default();
                let hint = match spec.kind {
                    _ if !default_text.is_empty() => default_text.clone(),
                    ParamKind::Icon => "fichier ou nom d'icône".into(),
                    ParamKind::Color => "#rrggbb".into(),
                    ParamKind::Keys => "ctrl+shift+t".into(),
                    ParamKind::Program => "firefox, ~/bin/outil…".into(),
                    _ if spec.optional => "facultatif".into(),
                    _ => String::new(),
                };
                if ui
                    .add(
                        TextEdit::singleline(&mut text)
                            .hint_text(hint)
                            .desired_width(ui.available_width()),
                    )
                    .text_menu()
                    .changed()
                {
                    if text.is_empty() && !spec.required() {
                        params.remove(&spec.name);
                    } else {
                        params.insert(spec.name.clone(), toml::Value::String(text));
                    }
                }
            }
        }
    });
    if spec.kind == ParamKind::Secret {
        let name = params
            .get(&spec.name)
            .and_then(toml::Value::as_str)
            .unwrap_or("");
        secret_value(ui, key, &spec.name, name.trim());
    }
    if missing {
        ui.horizontal(|ui| {
            ui.add_sized([96.0, 14.0], egui::Label::new(""));
            ui.label(
                RichText::new("obligatoire")
                    .small()
                    .color(Color32::from_rgb(240, 90, 90)),
            );
        });
    }
}

/// Removes a parameter set over its declared default, which then applies
/// again, its later changes in the script included.
fn reset_button(ui: &mut Ui, params: &mut BTreeMap<String, toml::Value>, spec: &ParamSpec) {
    if spec.default.is_some()
        && params.contains_key(&spec.name)
        && ui
            .small_button("↺")
            .on_hover_text("Valeur par défaut")
            .clicked()
    {
        params.remove(&spec.name);
    }
}

/// Removes an optional parameter that has no default: the script then gets
/// nil.
fn clear_button(ui: &mut Ui, params: &mut BTreeMap<String, toml::Value>, spec: &ParamSpec) {
    if spec.optional
        && spec.default.is_none()
        && params.contains_key(&spec.name)
        && ui
            .small_button("×")
            .on_hover_text("Effacer : le paramètre n'est plus donné au script")
            .clicked()
    {
        params.remove(&spec.name);
    }
}

/// What the editor knows of a secret field: the value being typed or shown,
/// never saved anywhere but the keyring, and whether the keyring has the name.
#[derive(Clone, Debug, Default, PartialEq)]
struct SecretField {
    /// The button and the secret name the value belongs to.
    owner: (String, String),
    value: String,
    reveal: bool,
    /// The name looked up, and the answer.
    status: Option<(String, Result<bool, String>)>,
}

impl SecretField {
    /// The field for the secret `name` of the button `key`: blank, hidden and
    /// looked up again when either changed, so that a value typed or shown for
    /// one secret is never stored under another name.
    fn for_owner(self, key: &str, name: &str) -> Self {
        if self.owner.0 == key && self.owner.1 == name {
            self
        } else {
            SecretField {
                owner: (key.to_owned(), name.to_owned()),
                ..Default::default()
            }
        }
    }
}

fn secrets_changed_id() -> egui::Id {
    egui::Id::unique("deckoder-secrets-changed")
}

/// Whether a secret was stored since the last call.
pub fn take_secrets_changed(ctx: &egui::Context) -> bool {
    ctx.data_mut(|d| d.remove_temp::<bool>(secrets_changed_id()))
        .unwrap_or(false)
}

/// The value of the secret `name`: masked, shown on demand, stored in the
/// keyring by « Enregistrer ».
fn secret_value(ui: &mut Ui, key: &str, param: &str, name: &str) {
    let id = ui.make_persistent_id(("secret", param));
    let mut f = ui
        .data_mut(|d| d.get_temp::<SecretField>(id))
        .unwrap_or_default()
        .for_owner(key, name);
    if !name.is_empty() && f.status.as_ref().is_none_or(|(n, _)| n != name) {
        let found = deckoder_platform::secrets::get(name).map(|v| v.is_some());
        f.status = Some((name.to_owned(), found));
    }
    let found = f
        .status
        .as_ref()
        .filter(|(n, _)| n == name)
        .map(|(_, r)| r.clone());
    ui.horizontal(|ui| {
        ui.add_sized([96.0, 18.0], egui::Label::new(""));
        let hint = match &found {
            Some(Ok(true)) => "••••••",
            _ => "valeur",
        };
        ui.add(
            TextEdit::singleline(&mut f.value)
                .password(!f.reveal)
                .hint_text(hint)
                .desired_width(ui.available_width() - 150.0),
        )
        .text_menu();
        let eye = if f.reveal { "Masquer" } else { "Voir" };
        if ui
            .small_button(eye)
            .on_hover_text("Affiche la valeur, celle du trousseau si rien n'est saisi")
            .clicked()
        {
            f.reveal = !f.reveal;
            // Shows the stored value when nothing is typed.
            if f.reveal && f.value.is_empty() && matches!(found, Some(Ok(true))) {
                match deckoder_platform::secrets::get(name) {
                    Ok(Some(v)) => f.value = v,
                    Ok(None) => {}
                    Err(e) => f.status = Some((name.to_owned(), Err(e))),
                }
            }
        }
        let can_save = !name.is_empty() && !f.value.is_empty();
        if ui
            .add_enabled(can_save, egui::Button::new("Enregistrer"))
            .on_hover_text("Range la valeur dans le trousseau sous ce nom")
            .clicked()
        {
            match deckoder_platform::secrets::set(name, &f.value) {
                Ok(()) => {
                    f.value.clear();
                    f.reveal = false;
                    f.status = Some((name.to_owned(), Ok(true)));
                    ui.data_mut(|d| d.insert_temp(secrets_changed_id(), true));
                }
                Err(e) => f.status = Some((name.to_owned(), Err(e))),
            }
        }
    });
    if !name.is_empty() {
        ui.horizontal(|ui| {
            ui.add_sized([96.0, 14.0], egui::Label::new(""));
            let (text, color) = match &found {
                Some(Ok(true)) => (
                    "dans le trousseau".to_owned(),
                    Color32::from_rgb(90, 190, 110),
                ),
                Some(Ok(false)) => (
                    "absent du trousseau : saisis la valeur et enregistre".to_owned(),
                    Color32::from_rgb(240, 160, 60),
                ),
                Some(Err(e)) => (e.clone(), Color32::from_rgb(240, 90, 90)),
                None => (String::new(), Color32::GRAY),
            };
            ui.label(RichText::new(text).small().color(color));
        });
    }
    ui.data_mut(|d| d.insert_temp(id, f));
}

fn value_text(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// A number, a boolean, an array… as in TOML; anything else is text.
fn parse_value(s: &str) -> toml::Value {
    format!("v = {s}")
        .parse::<toml::Table>()
        .ok()
        .and_then(|mut t| t.remove("v"))
        .unwrap_or_else(|| toml::Value::String(s.to_owned()))
}

const KEYWORDS: [&str; 25] = [
    "and", "break", "continue", "do", "else", "elseif", "end", "export", "false", "for",
    "function", "if", "in", "local", "nil", "not", "or", "repeat", "return", "then", "true",
    "type", "typeof", "until", "while",
];
const BUILTINS: [&str; 16] = [
    "deck", "key", "print", "string", "math", "table", "os", "tostring", "tonumber", "pairs",
    "ipairs", "type", "error", "pcall", "select", "utf8",
];

/// Luau colouring, line by line; `error_lines` (1-based) get a red background.
fn highlight(text: &str, base: Color32, error_lines: &[usize]) -> LayoutJob {
    let font = FontId::monospace(13.0);
    let keyword = Color32::from_rgb(198, 120, 221);
    let string = Color32::from_rgb(152, 195, 121);
    let comment = Color32::from_rgb(120, 126, 136);
    let number = Color32::from_rgb(209, 154, 102);
    let builtin = Color32::from_rgb(97, 175, 239);
    let mut job = LayoutJob::default();
    for (i, line) in text.split_inclusive('\n').enumerate() {
        let background = if error_lines.contains(&(i + 1)) {
            Color32::from_rgba_unmultiplied(170, 40, 40, 90)
        } else {
            Color32::TRANSPARENT
        };
        let mut push = |s: &str, color: Color32| {
            job.append(
                s,
                0.0,
                TextFormat {
                    font_id: font.clone(),
                    color,
                    background,
                    ..Default::default()
                },
            );
        };
        let mut rest = line;
        while !rest.is_empty() {
            let c = rest.chars().next().expect("not empty");
            let len = if rest.starts_with("--") {
                let n = rest.trim_end_matches('\n').len();
                push(&rest[..n], comment);
                n
            } else if c == '"' || c == '\'' || c == '`' {
                let mut end = rest.len();
                let mut escaped = false;
                for (j, ch) in rest.char_indices().skip(1) {
                    if escaped {
                        escaped = false;
                    } else if ch == '\\' {
                        escaped = true;
                    } else if ch == c || ch == '\n' {
                        end = j + ch.len_utf8();
                        break;
                    }
                }
                push(&rest[..end], string);
                end
            } else if c.is_ascii_digit() {
                let n = rest
                    .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '.' || ch == '_'))
                    .unwrap_or(rest.len());
                push(&rest[..n], number);
                n
            } else if c.is_alphabetic() || c == '_' {
                let n = rest
                    .find(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
                    .unwrap_or(rest.len());
                let word = &rest[..n];
                let color = if KEYWORDS.contains(&word) {
                    keyword
                } else if BUILTINS.contains(&word) {
                    builtin
                } else {
                    base
                };
                push(word, color);
                n
            } else {
                let n = c.len_utf8();
                push(&rest[..n], base);
                n
            };
            rest = &rest[len..];
        }
    }
    job
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_parse_as_toml_or_text() {
        assert_eq!(parse_value("5"), toml::Value::Integer(5));
        assert_eq!(parse_value("true"), toml::Value::Boolean(true));
        assert_eq!(parse_value("Cafés"), toml::Value::String("Cafés".into()));
        assert_eq!(parse_value("\"5\""), toml::Value::String("5".into()));
        assert_eq!(value_text(&toml::Value::String("a b".into())), "a b");
        assert_eq!(value_text(&toml::Value::Float(0.5)), "0.5");
    }

    #[test]
    fn highlighting_keeps_every_character() {
        let src = "local x = \"a -- b\" -- note\nreturn { n = 1.5, f = deck.now }\n";
        let job = highlight(src, Color32::WHITE, &[2]);
        assert_eq!(job.text, src);
    }

    /// The script section, in a resizable side panel, keeps the panel's width.
    #[test]
    fn script_section_keeps_panel_width() {
        let mut button = Button {
            script: Some("compteur".into()),
            ..Default::default()
        };
        button
            .params
            .insert("titre".into(), toml::Value::String("Cafés".into()));
        button.params.insert("pas".into(), toml::Value::Integer(1));
        let names = vec!["compteur".to_string(), "horloge".to_string()];
        let layers = vec!["Main".to_string()];
        // A typed script: its form lays out a field of every kind.
        let src = r#"return { button = { label = "Essai", params = {
            { name = "titre", kind = "text" }, { name = "pas", kind = "number" },
            { name = "fond", kind = "color?" }, { name = "calque", kind = "layer" },
            { name = "gras", kind = "bool" }, { name = "touches", kind = "keys", default = "ctrl+c" },
        } } }"#;
        let btype = deckoder_script::describe("compteur", src).unwrap().unwrap();
        let mut new_param = String::new();
        let ctx = egui::Context::default();
        let mut widths = Vec::new();
        for _ in 0..30 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 800.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                let r = egui::Panel::right("inspector")
                    .resizable(true)
                    .default_size(360.0)
                    .show(ui, |ui| {
                        script_section(
                            ui,
                            "Main 1,1",
                            &mut button,
                            &names,
                            Some(&btype),
                            &layers,
                            &[],
                            &mut new_param,
                        );
                    });
                widths.push(r.response.rect.width());
            });
            out.textures_delta.clear();
        }
        let (first, last) = (widths[0], *widths.last().unwrap());
        assert!(
            (last - first).abs() < 0.5,
            "le volet s'est élargi : {first} → {last}"
        );
    }

    fn empty_profile(dir: &std::path::Path) -> Profile {
        Profile {
            dir: dir.into(),
            settings: Default::default(),
            layers: Default::default(),
        }
    }

    /// A script that exists but cannot be read shows its error: no template
    /// replaces it, and saving leaves the file alone.
    #[test]
    fn unreadable_script_is_never_written() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = empty_profile(tmp.path());
        std::fs::create_dir_all(tmp.path().join("scripts")).unwrap();
        let file = tmp.path().join("scripts/latin1.luau");
        let bytes = b"-- caf\xe9\nreturn {}\n";
        std::fs::write(&file, bytes).unwrap();
        let mut s = Scripts::default();
        s.open(&profile, "latin1").unwrap();
        assert_eq!(s.open.as_deref(), Some("latin1"));
        assert!(s.buffers["latin1"].error.is_some());
        assert!(!s.is_dirty());
        assert!(s.sources().is_empty());
        assert_eq!(s.save(&profile).unwrap(), 0);
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
        // A missing file opens as a new script.
        s.open(&profile, "absent").unwrap();
        assert!(s.is_dirty());
    }

    /// Only simple names, in the directory of their kind, are read or written.
    #[test]
    fn script_names_stay_in_the_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("profil");
        std::fs::create_dir_all(&dir).unwrap();
        let profile = empty_profile(&dir);
        std::fs::write(
            tmp.path().join("ailleurs.luau"),
            r#"return { button = { label = "Hors profil" } }"#,
        )
        .unwrap();
        assert_eq!(
            script_file(&profile, "horloge").unwrap(),
            dir.join("scripts/horloge.luau")
        );
        assert_eq!(
            script_file(&profile, "layers/Pavé").unwrap(),
            dir.join("layers/Pavé.luau")
        );
        let mut s = Scripts::default();
        for bad in [
            "../ailleurs",
            "layers/../../ailleurs",
            "layers/",
            "a/b",
            "..",
            "/etc/x",
            "",
        ] {
            assert!(script_file(&profile, bad).is_err(), "{bad}");
            assert!(s.open(&profile, bad).is_err(), "{bad}");
            assert!(s.button_type(&profile, bad).is_none(), "{bad}");
        }
        assert!(s.open.is_none());
        assert_eq!(s.save(&profile).unwrap(), 0);
    }

    /// A directory or a file of the profile that is a symbolic link is
    /// neither read nor written, wherever it leads; only the profile itself
    /// may be reached through a link.
    #[test]
    fn script_links_are_refused() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("ailleurs");
        std::fs::create_dir_all(&outside).unwrap();
        let theirs = r#"return { button = { label = "Hors profil" } }"#;
        std::fs::write(outside.join("x.luau"), theirs).unwrap();
        std::fs::write(outside.join("Pavé.luau"), theirs).unwrap();
        let refused = |profile: &Profile, name: &str| {
            let mut s = Scripts::default();
            let e = script_file(profile, name).unwrap_err();
            assert!(e.contains("lien symbolique refusé"), "{name} : {e}");
            assert!(s.open(profile, name).is_err(), "{name}");
            assert!(s.button_type(profile, name).is_none(), "{name}");
            assert!(s.open.is_none() && s.buffers.is_empty(), "{name}");
        };

        // The directories themselves are links out.
        let linked = tmp.path().join("lié");
        std::fs::create_dir_all(&linked).unwrap();
        symlink(&outside, linked.join("scripts")).unwrap();
        symlink(&outside, linked.join("layers")).unwrap();
        for name in ["x", "layers/Pavé", "neuf"] {
            refused(&empty_profile(&linked), name);
        }

        // Files that are links: out, nowhere, or to another file inside.
        let dir = tmp.path().join("profil");
        std::fs::create_dir_all(dir.join("scripts/outils")).unwrap();
        std::fs::write(dir.join("scripts/horloge.luau"), "return {}\n").unwrap();
        std::fs::write(dir.join("scripts/outils/minuteur.luau"), "return {}\n").unwrap();
        symlink(outside.join("x.luau"), dir.join("scripts/x.luau")).unwrap();
        symlink(outside.join("absent.luau"), dir.join("scripts/mort.luau")).unwrap();
        symlink("horloge.luau", dir.join("scripts/alias.luau")).unwrap();
        symlink("outils/minuteur.luau", dir.join("scripts/minuteur.luau")).unwrap();
        let profile = empty_profile(&dir);
        for name in ["x", "mort", "alias", "minuteur"] {
            refused(&profile, name);
        }
        assert!(script_file(&profile, "horloge").is_ok());
        // Reached through a link to the profile itself: accepted.
        symlink(&dir, tmp.path().join("raccourci")).unwrap();
        assert!(script_file(&empty_profile(&tmp.path().join("raccourci")), "horloge").is_ok());

        // Directories that are links to other directories of the profile.
        let shared = tmp.path().join("partagé");
        std::fs::create_dir_all(shared.join("shared/scripts")).unwrap();
        std::fs::create_dir_all(shared.join("shared/layers")).unwrap();
        std::fs::write(shared.join("shared/scripts/horloge.luau"), "return {}\n").unwrap();
        std::fs::write(shared.join("shared/layers/Pavé.luau"), "return {}\n").unwrap();
        symlink("shared/scripts", shared.join("scripts")).unwrap();
        symlink("shared/layers", shared.join("layers")).unwrap();
        for name in ["horloge", "layers/Pavé", "neuf"] {
            refused(&empty_profile(&shared), name);
        }

        // A script opened before its directory became a link is not written
        // there.
        let later = tmp.path().join("plus-tard");
        std::fs::create_dir_all(&later).unwrap();
        let profile = empty_profile(&later);
        let mut s = Scripts::default();
        s.create(&profile, "y").unwrap();
        s.set_text("y", "-- changé\n");
        std::fs::remove_dir_all(later.join("scripts")).unwrap();
        symlink(&outside, later.join("scripts")).unwrap();
        assert!(s.save(&profile).is_err());
        assert!(!outside.join("y.luau").exists());
        assert_eq!(
            std::fs::read_to_string(outside.join("x.luau")).unwrap(),
            theirs
        );
    }

    /// A value typed or shown for one secret is dropped when the name or the
    /// button changes, so that it cannot be stored under another name.
    #[test]
    fn secret_field_is_reset_for_another_name_or_key() {
        let shown = SecretField {
            owner: ("Main 1,1".into(), "pve".into()),
            value: "motdepasse".into(),
            reveal: true,
            status: Some(("pve".into(), Ok(true))),
        };
        assert_eq!(shown.clone().for_owner("Main 1,1", "pve"), shown);
        for (key, name) in [("Main 1,1", "pve2"), ("Main 1,2", "pve")] {
            let f = shown.clone().for_owner(key, name);
            assert!(f.value.is_empty() && !f.reveal && f.status.is_none());
            assert_eq!(f.owner, (key.to_string(), name.to_string()));
        }
    }

    // egui records widget labels, which these tests click by, only with
    // debug assertions (`Style::debug` does not exist without them).
    #[cfg(debug_assertions)]
    /// Runs one frame of `f` with `events`.
    fn frame(ctx: &egui::Context, events: Vec<egui::Event>, f: &mut dyn FnMut(&mut Ui)) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| f(ui));
        out.textures_delta.clear();
    }

    // egui records widget labels, which these tests click by, only with
    // debug assertions (`Style::debug` does not exist without them).
    #[cfg(debug_assertions)]
    /// Clicks the centre of the first widget of the last frame that `pick`
    /// accepts, if any.
    fn click(
        ctx: &egui::Context,
        pick: impl Fn(&egui::WidgetInfo) -> bool,
        f: &mut dyn FnMut(&mut Ui),
    ) -> bool {
        let at = ctx.viewport(|v| {
            let w = &v.prev_pass.widgets;
            w.layers()
                .find_map(|(_, ws)| ws.iter().find(|r| w.info(r.id).is_some_and(&pick)))
                .map(|r| r.rect.center())
        });
        let Some(at) = at else { return false };
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(ctx, vec![egui::Event::PointerMoved(at), button(true)], f);
        frame(ctx, vec![button(false)], f);
        frame(ctx, vec![], f);
        true
    }

    // egui records widget labels, which these tests click by, only with
    // debug assertions (`Style::debug` does not exist without them).
    #[cfg(debug_assertions)]
    /// An optional layer can be unset from its list, an optional number
    /// without default from its button.
    #[test]
    fn optional_params_can_be_removed() {
        let src = r#"return { button = { params = {
            { name = "calque", kind = "layer?" },
            { name = "intervalle_cache", kind = "number?" },
            { name = "cible", kind = "layer" },
        } } }"#;
        let t = deckoder_script::describe("pve", src).unwrap().unwrap();
        let layers = vec!["Dev".to_string(), "Main".to_string()];
        let mut params = BTreeMap::from([
            ("calque".to_string(), toml::Value::String("Dev".into())),
            ("intervalle_cache".to_string(), toml::Value::Integer(30)),
            ("cible".to_string(), toml::Value::String("Main".into())),
        ]);
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|s| s.debug.show_interactive_widgets = true);
        let mut f = |ui: &mut Ui| {
            for spec in &t.params {
                param_field(ui, "Main 1,1", &mut params, spec, &layers);
            }
        };
        frame(&ctx, vec![], &mut f);
        let label = |l: &'static str| move |i: &egui::WidgetInfo| i.label.as_deref() == Some(l);
        assert!(click(&ctx, label("×"), &mut f));
        assert!(click(&ctx, |i| i.role == egui::Role::ComboBox, &mut f));
        assert!(click(&ctx, label("aucun"), &mut f));
        drop(f);
        assert!(!params.contains_key("intervalle_cache"), "{params:?}");
        assert!(!params.contains_key("calque"), "{params:?}");
        assert_eq!(params["cible"].as_str(), Some("Main"));
    }

    // egui records widget labels, which these tests click by, only with
    // debug assertions (`Style::debug` does not exist without them).
    #[cfg(debug_assertions)]
    /// A boolean or a number set over its declared default can be reset to it.
    #[test]
    fn overridden_defaults_can_be_reset() {
        let src = r#"return { button = { params = {
            { name = "gras", kind = "bool", default = true },
            { name = "pas", kind = "number", default = 1 },
        } } }"#;
        let t = deckoder_script::describe("compteur", src).unwrap().unwrap();
        let mut params = BTreeMap::from([
            ("gras".to_string(), toml::Value::Boolean(false)),
            ("pas".to_string(), toml::Value::Integer(5)),
        ]);
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|s| s.debug.show_interactive_widgets = true);
        let mut f = |ui: &mut Ui| {
            for spec in &t.params {
                param_field(ui, "Main 1,1", &mut params, spec, &[]);
            }
        };
        frame(&ctx, vec![], &mut f);
        let reset = |i: &egui::WidgetInfo| i.label.as_deref() == Some("↺");
        assert!(click(&ctx, reset, &mut f));
        assert!(click(&ctx, reset, &mut f));
        // Both at their default: no reset left.
        assert!(!click(&ctx, reset, &mut f));
        drop(f);
        assert!(params.is_empty(), "{params:?}");
    }

    /// A file has one name only: a second name made by a link inside the
    /// profile is refused, so that no two buffers edit the same file.
    #[test]
    fn aliases_get_no_buffer_of_their_own() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::create_dir_all(dir.join("layers")).unwrap();
        std::fs::write(dir.join("scripts/minuteur.luau"), "return {}\n").unwrap();
        std::fs::write(dir.join("layers/Pavé.luau"), "return {}\n").unwrap();
        symlink("minuteur.luau", dir.join("scripts/alias.luau")).unwrap();
        symlink("Pavé.luau", dir.join("layers/Double.luau")).unwrap();
        let mut profile = empty_profile(dir);
        for name in ["Pavé", "Double"] {
            profile.add_layer(name).unwrap();
            profile.layers.get_mut(name).unwrap().generated = true;
        }
        let mut s = Scripts::default();
        for (target, alias) in [("minuteur", "alias"), ("layers/Pavé", "layers/Double")] {
            s.open(&profile, target).unwrap();
            s.buffers.get_mut(target).unwrap().text = "-- modifié\nreturn {}\n".into();
            let e = s.open(&profile, alias).unwrap_err();
            assert!(e.contains("lien symbolique refusé"), "{e}");
            assert_eq!(s.open.as_deref(), Some(target));
        }
        assert_eq!(s.buffers.len(), 2);
        assert_eq!(s.save(&profile).unwrap(), 2);
        for (link, target) in [
            ("scripts/alias.luau", "scripts/minuteur.luau"),
            ("layers/Double.luau", "layers/Pavé.luau"),
        ] {
            let meta = std::fs::symlink_metadata(dir.join(link)).unwrap();
            assert!(meta.file_type().is_symlink(), "{link}");
            assert_eq!(
                std::fs::read_to_string(dir.join(target)).unwrap(),
                "-- modifié\nreturn {}\n",
                "{target}"
            );
        }
    }

    /// The generator of a layer that is no longer generated (converted,
    /// deleted, or never created) is not written: it would sit next to the
    /// layer's file, or bring a deleted layer back.
    #[test]
    fn generators_of_layers_no_longer_generated_are_not_written() {
        let tmp = tempfile::tempdir().unwrap();
        let mut profile = empty_profile(tmp.path());
        profile.add_layer("Écrit").unwrap();
        profile.add_layer("Généré").unwrap();
        profile.layers.get_mut("Généré").unwrap().generated = true;
        let mut s = Scripts::default();
        for name in ["layers/Écrit", "layers/Absent", "layers/Généré"] {
            s.open(&profile, name).unwrap();
        }
        assert!(s.is_dirty());
        assert_eq!(s.save(&profile).unwrap(), 1);
        assert!(tmp.path().join("layers/Généré.luau").exists());
        assert!(!tmp.path().join("layers/Écrit.luau").exists());
        assert!(!tmp.path().join("layers/Absent.luau").exists());
        // Their text is dropped with them: nothing is left unsaved.
        assert!(!s.is_dirty());
        assert!(s.sources().is_empty());
    }

    #[test]
    fn saving_writes_only_changed_scripts() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = Profile {
            dir: tmp.path().into(),
            settings: Default::default(),
            layers: Default::default(),
        };
        let mut s = Scripts::default();
        // Created on disk at once, so that a key may refer to it.
        s.create(&profile, "neuf").unwrap();
        assert!(!s.is_dirty());
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("scripts/neuf.luau")).unwrap(),
            template("neuf")
        );
        s.set_text("neuf", "-- à moi\n");
        assert!(s.is_dirty());
        assert_eq!(s.sources().len(), 1);
        assert_eq!(s.save(&profile).unwrap(), 1);
        assert!(!s.is_dirty());
        assert!(s.sources().is_empty());
        assert_eq!(s.save(&profile).unwrap(), 0);
        assert_eq!(profile.script_names(), ["neuf"]);
        assert!(s.create(&profile, "neuf").is_err());
        assert!(s.create(&profile, "../x").is_err());
        // Names the profile takes are taken, quoted in the template.
        for name in ["volume+", "l'heure", "dit \"oui\""] {
            s.create(&profile, name).unwrap();
            let text = std::fs::read_to_string(script_file(&profile, name).unwrap()).unwrap();
            assert!(
                deckoder_script::describe(name, &text).is_ok(),
                "{name}: {text}"
            );
        }
    }

    /// A generator written at creation gets its last saved text or the
    /// template, never a draft kept from before: that one waits for Ctrl+S.
    #[test]
    fn new_file_is_never_a_draft() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = Profile {
            dir: tmp.path().into(),
            settings: Default::default(),
            layers: Default::default(),
        };
        let mut s = Scripts::default();
        s.open(&profile, "layers/Gen").unwrap();
        s.set_text("layers/Gen", "return {");
        s.write_new_file(&profile, "layers/Gen").unwrap();
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("layers/Gen.luau")).unwrap(),
            LAYER_TEMPLATE
        );
        assert!(s.is_dirty());
        assert!(deckoder_script::describe("x", "return {").is_err());
    }
}
