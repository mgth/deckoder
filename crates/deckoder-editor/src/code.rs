//! Scripts in the editor: unsaved text, the code panel, the inspector section.

use std::collections::{BTreeMap, HashMap};

use deckoder_engine::ScriptError;
use deckoder_model::{Button, Profile, SCRIPT_EXT, SCRIPTS_DIR, valid_layer_name};
use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, RichText, TextEdit, Ui};

/// The scripts opened in the editor, with their unsaved text.
#[derive(Default)]
pub struct Scripts {
    buffers: BTreeMap<String, Buffer>,
    /// Script shown in the code panel.
    pub open: Option<String>,
}

struct Buffer {
    text: String,
    /// Text on disk; `None` for a script not written yet.
    saved: Option<String>,
}

impl Buffer {
    fn is_dirty(&self) -> bool {
        self.saved.as_ref() != Some(&self.text)
    }
}

impl Scripts {
    /// Shows `name` in the code panel, reading it from the profile if needed.
    pub fn open(&mut self, profile: &Profile, name: &str) {
        if !self.buffers.contains_key(name) {
            let buffer = match std::fs::read_to_string(profile.script_path(name)) {
                Ok(text) => Buffer {
                    saved: Some(text.clone()),
                    text,
                },
                Err(_) => Buffer {
                    text: template(name),
                    saved: None,
                },
            };
            self.buffers.insert(name.to_owned(), buffer);
        }
        self.open = Some(name.to_owned());
    }

    /// A new script from the template, opened in the code panel.
    pub fn create(&mut self, profile: &Profile, name: &str) -> Result<(), String> {
        if !valid_layer_name(name) || name.contains('.') {
            return Err("nom invalide : lettres, chiffres, tirets".into());
        }
        if self.buffers.contains_key(name) || profile.script_path(name).exists() {
            return Err(format!("le script « {name} » existe déjà"));
        }
        self.open(profile, name);
        Ok(())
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

    pub fn names(&self) -> impl Iterator<Item = &String> {
        self.buffers.keys()
    }

    /// Writes the changed scripts; returns how many.
    pub fn save(&mut self, profile: &Profile) -> std::io::Result<usize> {
        let mut n = 0;
        for (name, b) in &mut self.buffers {
            if !b.is_dirty() {
                continue;
            }
            let path = profile.script_path(name);
            std::fs::create_dir_all(path.parent().expect("script path has a parent"))?;
            let tmp = path.with_extension(format!("{SCRIPT_EXT}.tmp"));
            std::fs::write(&tmp, &b.text)?;
            std::fs::rename(&tmp, &path)?;
            b.saved = Some(b.text.clone());
            n += 1;
        }
        Ok(n)
    }

    /// Takes the files as they are on disk, dropping unsaved text.
    pub fn discard_changes(&mut self, profile: &Profile) {
        self.buffers.retain(
            |name, b| match std::fs::read_to_string(profile.script_path(name)) {
                Ok(text) => {
                    b.saved = Some(text.clone());
                    b.text = text;
                    true
                }
                Err(_) => false,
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

    /// Follows files changed on disk, for the scripts without unsaved text.
    pub fn refresh_from_disk(&mut self, profile: &Profile) {
        for (name, b) in &mut self.buffers {
            if !b.is_dirty()
                && let Ok(text) = std::fs::read_to_string(profile.script_path(name))
            {
                b.saved = Some(text.clone());
                b.text = text;
            }
        }
    }
}

/// Text of a new script.
pub fn template(name: &str) -> String {
    format!(
        r#"-- {name} : décrivez ici ce que fait la touche.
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
        key.text = "{name}\n" .. key.state.n
        key.text_position = "center"
    end,
}}
"#
    )
}

const HELP: &str = r#"return {
  every = 1,   -- secondes entre deux tick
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
key.state   gardé quand le script change
key.params  params du bouton
key.pos  key.layer

deck.show(c)  deck.hide(c)  deck.toggle(c)
deck.back_to(c)   deck.visible(c)
deck.launch(prog, {args…})
deck.open(url)    deck.now()
deck.keys("ctrl+c")  deck.type(txt)
deck.volume(dev?) → niveau, coupé
deck.set_volume("+5%", dev?)
deck.window() → class, title…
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
        ui.label(RichText::new(format!("{SCRIPTS_DIR}/{name}.{SCRIPT_EXT}")).strong());
        if buffer.saved.is_none() {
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

    let mine: Vec<&ScriptError> = errors.iter().filter(|e| e.script == name).collect();
    let mut error_lines = Vec::new();
    for e in &mine {
        let marker = format!("{SCRIPTS_DIR}/{name}.{SCRIPT_EXT}:");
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
                            egui::Label::new(RichText::new(HELP).monospace().size(11.5)).extend(),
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
            );
        });
    action
}

/// What the inspector's script section asks the app for.
pub enum ScriptUi {
    None,
    Open(String),
    New,
}

/// Script choice and parameters of a button.
pub fn script_section(
    ui: &mut Ui,
    button: &mut Button,
    names: &[String],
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
        out = ScriptUi::Open(script);
    }
    for e in errors {
        ui.colored_label(Color32::from_rgb(240, 90, 90), &e.message);
    }

    ui.add_space(4.0);
    ui.label(RichText::new("Paramètres (key.params)").strong());
    let mut remove = None;
    let entries: Vec<(String, toml::Value)> = button
        .params
        .iter()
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
        );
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
                        script_section(ui, &mut button, &names, &[], &mut new_param);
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

    #[test]
    fn saving_writes_only_changed_scripts() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = Profile {
            dir: tmp.path().into(),
            settings: Default::default(),
            layers: Default::default(),
        };
        let mut s = Scripts::default();
        s.create(&profile, "neuf").unwrap();
        assert!(s.is_dirty());
        assert_eq!(s.sources().len(), 1);
        assert_eq!(s.save(&profile).unwrap(), 1);
        assert!(!s.is_dirty());
        assert!(s.sources().is_empty());
        assert_eq!(s.save(&profile).unwrap(), 0);
        assert_eq!(profile.script_names(), ["neuf"]);
        assert!(s.create(&profile, "neuf").is_err());
        assert!(s.create(&profile, "../x").is_err());
    }
}
