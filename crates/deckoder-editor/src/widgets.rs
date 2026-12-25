//! Inspector widgets: optional values, appearance, actions.

use std::path::Path;

use deckoder_ipc::AppSummary;
use deckoder_model::{
    Action, ActiveStyle, AppContext, Appearance, AudioDevice, Button, Color, DeckSettings,
    LaunchMode, LayerOp, MAX_WAIT_SECONDS, TextPosition, VolumeChange, is_web_url,
};
use egui::{Color32, ComboBox, RichText, Slider, TextEdit, Ui};

use crate::drop::{import_icon, join_args, split_args};

/// What the inspector needs besides the button itself.
pub struct Context<'a> {
    pub layers: &'a [String],
    /// Profile-wide style, shown where the button leaves a value unset.
    pub defaults: &'a Appearance,
    pub profile_dir: &'a Path,
    /// Icons of web sites, for the keys that open one.
    pub favicons: Option<&'a deckoder_engine::Favicons>,
    /// Applications connected to the daemon, for their commands.
    pub apps: &'a [AppSummary],
}

pub fn to_egui(c: Color) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r, c.g, c.b, c.a)
}

pub fn from_egui(c: Color32) -> Color {
    let [r, g, b, a] = c.to_srgba_unmultiplied();
    Color { r, g, b, a }
}

/// A small button that clears an optional value back to its default.
fn reset<T>(ui: &mut Ui, value: &mut Option<T>) {
    if value.is_some()
        && ui
            .small_button("×")
            .on_hover_text("Revenir à la valeur par défaut")
            .clicked()
    {
        *value = None;
    }
}

fn row(ui: &mut Ui, label: &str, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.add_sized([96.0, 18.0], egui::Label::new(label));
        add(ui);
    });
}

const TYPE_HELP: &str = "Tapé avec la disposition du clavier ; pas de caractères à \
touche morte (ê, ü…).\n\
Entre accolades, des touches : {Suppr}, {Entrée}, {Tab}, {ctrl+a}, {ctrl+k ctrl+c}…\n\
{{ et }} tapent une accolade.";

/// Couper, Copier, Coller and Tout sélectionner on a right click of a text field.
pub trait TextMenu {
    fn text_menu(self) -> Self;
}

impl TextMenu for egui::Response {
    fn text_menu(self) -> Self {
        use egui::ViewportCommand;
        use egui::text::{CCursor, CCursorRange};
        use egui::text_edit::TextEditState;
        let id = self.id;
        self.context_menu(|ui| {
            let ctx = ui.ctx().clone();
            let selected = TextEditState::load(&ctx, id)
                .and_then(|s| s.cursor.char_range())
                .is_some_and(|r| !r.is_empty());
            // The menu took the focus: give it back to the field, whose selection
            // is kept, then let the platform cut, copy or paste as with the keys.
            let command = |cmd: ViewportCommand| {
                ctx.memory_mut(|m| m.request_focus(id));
                ctx.send_viewport_cmd(cmd);
            };
            for (label, shortcut, cmd, enabled) in [
                ("Couper", "Ctrl+X", ViewportCommand::RequestCut, selected),
                ("Copier", "Ctrl+C", ViewportCommand::RequestCopy, selected),
                ("Coller", "Ctrl+V", ViewportCommand::RequestPaste, true),
            ] {
                if ui
                    .add_enabled(enabled, egui::Button::new(label).shortcut_text(shortcut))
                    .clicked()
                {
                    command(cmd);
                    ui.close();
                }
            }
            ui.separator();
            if ui
                .add(egui::Button::new("Tout sélectionner").shortcut_text("Ctrl+A"))
                .clicked()
            {
                let mut state = TextEditState::load(&ctx, id).unwrap_or_default();
                // Clamped to the text by the field.
                state.cursor.set_char_range(Some(CCursorRange::two(
                    CCursor::new(0),
                    CCursor::new(usize::MAX),
                )));
                state.store(&ctx, id);
                ctx.memory_mut(|m| m.request_focus(id));
                ui.close();
            }
        });
        self
    }
}

/// A field followed by a "…" button; returns whether the button was clicked.
/// Laid out right to left so the field takes exactly the room the button
/// leaves: reserving a fixed width for the button overflowed by a few pixels,
/// which widened the side panel a little more each frame.
fn field_and_button(ui: &mut Ui, tip: &str, field: impl FnOnce(&mut Ui)) -> bool {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let clicked = ui.button("…").on_hover_text(tip).clicked();
        field(ui);
        clicked
    })
    .inner
}

pub fn opt_slider(
    ui: &mut Ui,
    label: &str,
    value: &mut Option<f32>,
    default: f32,
    range: std::ops::RangeInclusive<f32>,
) {
    row(ui, label, |ui| {
        let mut v = value.unwrap_or(default);
        let r = ui.add(Slider::new(&mut v, range).fixed_decimals(2));
        if r.changed() {
            *value = Some(v);
        }
        reset(ui, value);
    });
}

pub fn opt_color(ui: &mut Ui, label: &str, value: &mut Option<Color>, default: Color) {
    row(ui, label, |ui| {
        let mut c = to_egui(value.unwrap_or(default));
        if ui.color_edit_button_srgba(&mut c).changed() {
            *value = Some(from_egui(c));
        }
        if value.is_none() {
            ui.label(RichText::new("par défaut").weak());
        }
        reset(ui, value);
    });
}

/// A text field for an optional string; empty means unset.
pub fn opt_text(ui: &mut Ui, label: &str, value: &mut Option<String>, hint: &str, multiline: bool) {
    row(ui, label, |ui| {
        let mut s = value.clone().unwrap_or_default();
        let edit = if multiline {
            TextEdit::multiline(&mut s).desired_rows(2)
        } else {
            TextEdit::singleline(&mut s)
        };
        if ui
            .add(edit.hint_text(hint).desired_width(ui.available_width()))
            .text_menu()
            .changed()
        {
            *value = (!s.is_empty()).then_some(s);
        }
    });
}

fn layer_combo(ui: &mut Ui, id: &str, layer: &mut String, layers: &[String]) {
    ComboBox::from_id_salt(id)
        .selected_text(layer.as_str())
        .width(160.0)
        .show_ui(ui, |ui| {
            for name in layers {
                ui.selectable_value(layer, name.clone(), name);
            }
        });
}

pub fn appearance_editor(
    ui: &mut Ui,
    a: &mut Appearance,
    cx: &Context,
    status: &mut Option<String>,
) {
    let d = cx.defaults;
    row(ui, "Icône", |ui| {
        let pick = field_and_button(ui, "Choisir un fichier", |ui| {
            let mut s = a.icon.clone().unwrap_or_default();
            if ui
                .add(
                    TextEdit::singleline(&mut s)
                        .hint_text("automatique")
                        .desired_width(ui.available_width()),
                )
.text_menu()
                .on_hover_text(
                    "Nom d'icône du thème (firefox, utilities-terminal…) ou fichier SVG/PNG du profil",
                )
                .changed()
            {
                a.icon = (!s.is_empty()).then_some(s);
            }
        });
        if pick
            && let Some(file) = rfd::FileDialog::new()
                .add_filter("Images", &["svg", "svgz", "png", "jpg", "jpeg"])
                .set_directory(cx.profile_dir.join(crate::drop::ICONS_DIR))
                .pick_file()
        {
            match import_icon(&file, cx.profile_dir) {
                Ok(p) => a.icon = Some(p),
                Err(e) => *status = Some(e),
            }
        }
    });
    opt_slider(
        ui,
        "Taille icône",
        &mut a.icon_scale,
        d.icon_scale.unwrap_or(0.8),
        0.1..=1.0,
    );
    opt_text(ui, "Texte", &mut a.text, "aucun", true);
    row(ui, "Position", |ui| {
        let current = a.text_position.or(d.text_position).unwrap_or_default();
        let mut p = current;
        for (v, label) in [
            (TextPosition::Top, "Haut"),
            (TextPosition::Center, "Centre"),
            (TextPosition::Bottom, "Bas"),
        ] {
            ui.selectable_value(&mut p, v, label);
        }
        if p != current {
            a.text_position = Some(p);
        }
        reset(ui, &mut a.text_position);
    });
    opt_slider(
        ui,
        "Taille texte",
        &mut a.text_size,
        d.text_size.unwrap_or(0.2),
        0.05..=0.5,
    );
    row(ui, "Gras", |ui| {
        let mut b = a.bold.or(d.bold).unwrap_or(false);
        if ui.checkbox(&mut b, "").changed() {
            a.bold = Some(b);
        }
        reset(ui, &mut a.bold);
    });
    opt_color(
        ui,
        "Couleur texte",
        &mut a.text_color,
        d.text_color.unwrap_or(Color::WHITE),
    );
    opt_color(
        ui,
        "Fond",
        &mut a.background,
        d.background.unwrap_or(Color::BLACK),
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    None,
    Launch,
    Open,
    Layer,
    UnstackTo,
    Keys,
    Type,
    Volume,
    Sequence,
    Wait,
    App,
}

/// What a key can do.
const KEY_KINDS: [Kind; 10] = [
    Kind::None,
    Kind::Launch,
    Kind::Open,
    Kind::Layer,
    Kind::UnstackTo,
    Kind::Keys,
    Kind::Type,
    Kind::Volume,
    Kind::App,
    Kind::Sequence,
];

/// What a step of a sequence can do.
const STEP_KINDS: [Kind; 9] = [
    Kind::Launch,
    Kind::Open,
    Kind::Layer,
    Kind::UnstackTo,
    Kind::Keys,
    Kind::Type,
    Kind::Volume,
    Kind::App,
    Kind::Wait,
];

fn kind_of(a: &Option<Action>) -> Kind {
    a.as_ref().map_or(Kind::None, kind_of_action)
}

fn kind_of_action(a: &Action) -> Kind {
    match a {
        Action::Launch { .. } => Kind::Launch,
        Action::Open { .. } => Kind::Open,
        Action::Layer { .. } => Kind::Layer,
        Action::UnstackTo { .. } => Kind::UnstackTo,
        Action::Keys { .. } => Kind::Keys,
        Action::Type { .. } => Kind::Type,
        Action::Volume { .. } => Kind::Volume,
        Action::Sequence { .. } => Kind::Sequence,
        Action::Wait { .. } => Kind::Wait,
        Action::App { .. } => Kind::App,
    }
}

fn kind_label(k: Kind) -> &'static str {
    match k {
        Kind::None => "Aucune",
        Kind::Launch => "Lancer un programme",
        Kind::Open => "Ouvrir une URL ou un fichier",
        Kind::Layer => "Afficher / cacher un calque",
        Kind::UnstackTo => "Revenir à un calque",
        Kind::Keys => "Raccourci clavier",
        Kind::Type => "Taper un texte",
        Kind::Volume => "Volume",
        Kind::Sequence => "Séquence d'actions",
        Kind::Wait => "Attendre",
        Kind::App => "Commande d'une application",
    }
}

/// A new action of kind `k`, with usable defaults.
fn new_action(k: Kind, cx: &Context) -> Option<Action> {
    let first_layer = cx.layers.first().cloned().unwrap_or_default();
    Some(match k {
        Kind::None => return None,
        Kind::Launch => Action::Launch {
            program: String::new(),
            args: vec![],
            mode: LaunchMode::Single,
            working_dir: None,
        },
        Kind::Open => Action::Open {
            target: String::new(),
            browser: vec![],
        },
        Kind::Layer => Action::Layer {
            op: LayerOp::Toggle,
            layer: first_layer,
        },
        Kind::UnstackTo => Action::UnstackTo {
            layer: first_layer,
            included: false,
        },
        Kind::Keys => Action::Keys {
            keys: String::new(),
        },
        Kind::Type => Action::Type {
            text: String::new(),
        },
        Kind::Volume => Action::Volume {
            device: AudioDevice::Output,
            change: VolumeChange::Up(5),
        },
        Kind::Sequence => Action::Sequence { actions: vec![] },
        Kind::Wait => Action::Wait { seconds: 0.5 },
        Kind::App => Action::App {
            app: cx.apps.first().map(|a| a.app.clone()).unwrap_or_default(),
            command: String::new(),
            args: Default::default(),
        },
    })
}

fn kind_combo(ui: &mut Ui, kind: &mut Kind, kinds: &[Kind], width: f32) {
    ComboBox::from_id_salt("action-kind")
        .selected_text(kind_label(*kind))
        .width(width)
        .show_ui(ui, |ui| {
            for &k in kinds {
                ui.selectable_value(kind, k, kind_label(k));
            }
        });
}

pub fn action_editor(ui: &mut Ui, action: &mut Option<Action>, cx: &Context) {
    let current = kind_of(action);
    let mut kind = current;
    row(ui, "Action", |ui| {
        kind_combo(ui, &mut kind, &KEY_KINDS, 200.0)
    });
    if kind != current {
        *action = match (kind, action.take()) {
            // The action so far becomes the first step.
            (Kind::Sequence, Some(first)) => Some(Action::Sequence {
                actions: vec![first],
            }),
            _ => new_action(kind, cx),
        };
    }
    action_fields(ui, action, cx);
}

/// What to do with a step once the list has been drawn.
enum StepEdit {
    Up(usize),
    Down(usize),
    Remove(usize),
}

fn sequence_editor(ui: &mut Ui, actions: &mut Vec<Action>, cx: &Context) {
    let n = actions.len();
    let mut edit = None;
    for (i, step) in actions.iter_mut().enumerate() {
        ui.push_id(("step", i), |ui| {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                let current = kind_of_action(step);
                let mut kind = current;
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{}.", i + 1)).strong());
                    kind_combo(ui, &mut kind, &STEP_KINDS, 170.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .small_button("×")
                            .on_hover_text("Retirer l'étape")
                            .clicked()
                        {
                            edit = Some(StepEdit::Remove(i));
                        }
                        if ui
                            .add_enabled(
                                i + 1 < n,
                                egui::Button::new(RichText::new("↓").monospace()).small(),
                            )
                            .on_hover_text("Descendre")
                            .clicked()
                        {
                            edit = Some(StepEdit::Down(i));
                        }
                        if ui
                            .add_enabled(
                                i > 0,
                                egui::Button::new(RichText::new("↑").monospace()).small(),
                            )
                            .on_hover_text("Monter")
                            .clicked()
                        {
                            edit = Some(StepEdit::Up(i));
                        }
                    });
                });
                if kind != current
                    && let Some(a) = new_action(kind, cx)
                {
                    *step = a;
                }
                let mut a = Some(step.clone());
                action_fields(ui, &mut a, cx);
                if let Some(a) = a
                    && a != *step
                {
                    *step = a;
                }
            });
        });
    }
    match edit {
        Some(StepEdit::Up(i)) => actions.swap(i - 1, i),
        Some(StepEdit::Down(i)) => actions.swap(i, i + 1),
        Some(StepEdit::Remove(i)) => {
            actions.remove(i);
        }
        None => {}
    }
    if actions.is_empty() {
        ui.label(RichText::new("Séquence vide : ajoutez des étapes.").weak());
    }
    ui.menu_button("Ajouter une étape", |ui| {
        for k in STEP_KINDS {
            if ui.button(kind_label(k)).clicked()
                && let Some(a) = new_action(k, cx)
            {
                actions.push(a);
            }
        }
    });
}

/// The fields of `action`, below its kind.
fn action_fields(ui: &mut Ui, action: &mut Option<Action>, cx: &Context) {
    match action {
        None => {}
        Some(Action::Launch {
            program,
            args,
            mode,
            working_dir,
        }) => {
            row(ui, "Programme", |ui| {
                let pick = field_and_button(ui, "Choisir un programme", |ui| {
                    ui.add(
                        TextEdit::singleline(program)
                            .hint_text("firefox, ~/bin/outil…")
                            .desired_width(ui.available_width()),
                    )
                    .text_menu();
                });
                if pick && let Some(f) = rfd::FileDialog::new().pick_file() {
                    *program = f.to_string_lossy().into_owned();
                }
            });
            row(ui, "Arguments", |ui| {
                args_edit(ui, args, "").on_hover_text(
                    "Séparés par des espaces ; \"guillemets\" pour un argument avec espaces",
                );
            });
            row(ui, "Instance", |ui| {
                for (v, label, tip) in [
                    (
                        LaunchMode::Single,
                        "Unique",
                        "Met sa fenêtre au premier plan si le programme tourne déjà",
                    ),
                    (
                        LaunchMode::Toggle,
                        "Bascule",
                        "Unique ; la réduit si elle est déjà devant",
                    ),
                    (
                        LaunchMode::Multiple,
                        "Multiple",
                        "Lance une nouvelle instance à chaque appui",
                    ),
                ] {
                    ui.selectable_value(mode, v, label).on_hover_text(tip);
                }
            });
            opt_text(ui, "Dossier", working_dir, "dossier de travail", false);
        }
        Some(Action::Open { target, browser }) => {
            row(ui, "Cible", |ui| {
                ui.add(
                    TextEdit::singleline(target)
                        .hint_text("https://… ou chemin de fichier")
                        .desired_width(ui.available_width()),
                )
                .text_menu();
            });
            if is_web_url(target) {
                row(ui, "Navigateur", |ui| {
                    browser_field(ui, browser, "celui du deck")
                });
                if let Some(f) = cx.favicons {
                    row(ui, "Icône du site", |ui| favicon_row(ui, f, target));
                }
            }
        }
        Some(Action::Layer { op, layer }) => {
            row(ui, "Opération", |ui| {
                for (v, label) in [
                    (LayerOp::Toggle, "Basculer"),
                    (LayerOp::Show, "Afficher"),
                    (LayerOp::Hide, "Cacher"),
                ] {
                    ui.selectable_value(op, v, label);
                }
            });
            row(ui, "Calque", |ui| {
                layer_combo(ui, "action-layer", layer, cx.layers)
            });
        }
        Some(Action::UnstackTo { layer, included }) => {
            row(ui, "Calque", |ui| {
                layer_combo(ui, "unstack-layer", layer, cx.layers)
            });
            row(ui, "", |ui| {
                ui.checkbox(included, "Cacher aussi ce calque");
            });
            ui.label(RichText::new("Cache tous les calques au-dessus de celui-ci.").weak());
        }
        Some(Action::Keys { keys }) => {
            row(ui, "Touches", |ui| {
                ui.add(
                    TextEdit::singleline(keys)
                        .hint_text("ctrl+shift+t")
                        .desired_width(ui.available_width()),
                )
                .text_menu()
                .on_hover_text(
                    "Combinaisons séparées par des espaces : « ctrl+k ctrl+c ».\n\
                     Modificateurs : ctrl, shift, alt, altgr, super.\n\
                     Touches : a, F5, Return, Escape, Delete, Home, Prior, XF86AudioPlay…",
                );
            });
        }
        Some(Action::Type { text }) => {
            row(ui, "Texte", |ui| {
                ui.add(
                    TextEdit::multiline(text)
                        .desired_rows(2)
                        .hint_text("bonjour{Entrée}")
                        .desired_width(ui.available_width()),
                )
                .text_menu()
                .on_hover_text(TYPE_HELP);
            });
        }
        Some(Action::Volume { device, change }) => {
            row(ui, "Périphérique", |ui| {
                ui.selectable_value(device, AudioDevice::Output, "Sortie");
                ui.selectable_value(device, AudioDevice::Input, "Micro");
            });
            volume_change_editor(ui, change);
        }
        Some(Action::Sequence { actions }) => sequence_editor(ui, actions, cx),
        Some(Action::App { app, command, args }) => app_command_editor(ui, app, command, args, cx),
        Some(Action::Wait { seconds }) => {
            row(ui, "Durée", |ui| {
                ui.add(
                    egui::DragValue::new(seconds)
                        .range(0.0..=MAX_WAIT_SECONDS)
                        .speed(0.05)
                        .max_decimals(2)
                        .suffix(" s"),
                )
                .on_hover_text("Le deck reste utilisable pendant l'attente");
            });
        }
    }
}

/// Application and command of an `app` action, picked among those the
/// connected applications offer, or typed.
fn app_command_editor(
    ui: &mut Ui,
    app: &mut String,
    command: &mut String,
    args: &AppContext,
    cx: &Context,
) {
    // Button first, then the field takes what is left: sized by hand, the field
    // overflowed and the panel grew.
    let right = egui::Layout::right_to_left(egui::Align::Center);
    row(ui, "Application", |ui| {
        ui.with_layout(right, |ui| {
            if !cx.apps.is_empty() {
                ui.menu_button("Choisir", |ui| {
                    for a in cx.apps {
                        if ui.selectable_label(*app == a.app, &a.app).clicked() {
                            *app = a.app.clone();
                            ui.close();
                        }
                    }
                });
            }
            ui.add(
                TextEdit::singleline(app)
                    .hint_text("freecad")
                    .desired_width(ui.available_width()),
            )
            .text_menu()
            .on_hover_text("Nom que l'application donne à Deckoder par son greffon");
        });
    });
    let known = cx.apps.iter().find(|a| a.app == *app);
    row(ui, "Commande", |ui| {
        ui.with_layout(right, |ui| {
            if let Some(a) = known {
                ui.menu_button("Choisir", |ui| {
                    ui.set_min_width(280.0);
                    egui::ScrollArea::vertical()
                        .max_height(360.0)
                        .show(ui, |ui| {
                            for c in &a.commands {
                                let label = if c.label.is_empty() { &c.id } else { &c.label };
                                let r = ui
                                    .selectable_label(*command == c.id, label)
                                    .on_hover_text(format!("{}\n{}", c.id, c.tooltip));
                                if r.clicked() {
                                    *command = c.id.clone();
                                    ui.close();
                                }
                            }
                            if a.commands.is_empty() {
                                ui.label(
                                    RichText::new("Aucune commande proposée pour l'instant").weak(),
                                );
                            }
                        });
                });
            }
            ui.add(
                TextEdit::singleline(command)
                    .hint_text("Std_ViewFitAll")
                    .desired_width(ui.available_width()),
            )
            .text_menu();
        });
    });
    let found = known.and_then(|a| a.commands.iter().find(|c| c.id == *command));
    let note = match (known, found) {
        (None, _) if app.is_empty() => "Nom de l'application attendu.".to_string(),
        (None, _) => format!(
            "« {app} » n'est pas connecté : la commande ne pourra pas être choisie dans une liste, \
             mais la touche marchera quand il le sera."
        ),
        (Some(_), Some(c)) if !c.label.is_empty() => {
            let state = if c.enabled {
                ""
            } else {
                " (inactive en ce moment)"
            };
            format!("{}{state}", c.label)
        }
        (Some(_), Some(_)) => String::new(),
        (Some(_), None) if command.is_empty() => "Choisissez une commande.".to_string(),
        (Some(_), None) => {
            "Commande absente de celles que l'application propose en ce moment.".to_string()
        }
    };
    if !note.is_empty() {
        ui.label(RichText::new(note).weak());
    }
    if !args.is_empty() {
        let list: Vec<String> = args
            .iter()
            .map(|(k, v)| format!("{k} = {}", v.display()))
            .collect();
        ui.label(RichText::new(format!("Arguments : {}", list.join(", "))).weak())
            .on_hover_text("Ils se modifient dans le fichier du calque");
    }
}

/// Conditions on the focused application's context, one `key = value` per
/// line, as in the layer file. Returns the new conditions when they changed
/// and read correctly.
pub fn context_editor(
    ui: &mut Ui,
    layer: &str,
    context: &AppContext,
    apps: &[AppSummary],
) -> Option<AppContext> {
    let id = ui.make_persistent_id(("layer-context", layer));
    let written = context_text(context);
    let mut text = ui.data(|d| d.get_temp::<String>(id)).unwrap_or(written);
    let mut out = None;
    row(ui, "Contexte", |ui| {
        let r = ui
            .add(
                TextEdit::multiline(&mut text)
                    .desired_rows(2)
                    .code_editor()
                    .hint_text("app = \"freecad\"\nworkbench = \"SketcherWorkbench\"")
                    .desired_width(ui.available_width()),
            )
            .text_menu()
            .on_hover_text(CONTEXT_HELP);
        let parsed = parse_context(&text);
        if r.changed()
            && let Ok(c) = &parsed
            && c != context
        {
            out = Some(c.clone());
        }
        if let Err(e) = &parsed {
            ui.label(RichText::new(e).color(Color32::from_rgb(240, 90, 90)));
        }
        if r.has_focus() {
            ui.data_mut(|d| d.insert_temp(id, text.clone()));
        } else {
            ui.data_mut(|d| d.remove::<String>(id));
        }
    });
    if !apps.is_empty() {
        row(ui, "", |ui| {
            ui.menu_button("Reprendre le contexte de…", |ui| {
                for a in apps {
                    let mut c = a.context.clone();
                    c.insert(
                        deckoder_model::APP_KEY.into(),
                        deckoder_model::ContextValue::Text(a.app.clone()),
                    );
                    if ui.button(&a.app).on_hover_text(context_text(&c)).clicked() {
                        ui.data_mut(|d| d.remove::<String>(id));
                        out = Some(c);
                        ui.close();
                    }
                }
            })
            .response
            .on_hover_text(
                "Remplace les conditions par ce que l'application fait en ce moment ; \
                 retirez ensuite les lignes qui ne comptent pas.",
            );
        });
    }
    out
}

const CONTEXT_HELP: &str = "Le calque s'affiche tant que l'application qui a le focus, connectée \
par son greffon, est dans cet état (et que « Applications » est satisfait, s'il est rempli).\n\n\
Une ligne par condition, comme dans le fichier du calque :\n\
  app = \"freecad\"            nom de l'application\n\
  workbench = \"SketcherWorkbench\"\n\
  workbench = [\"A\", \"B\"]     l'une ou l'autre\n\
  edit = true                présent, quelle que soit sa valeur\n\
  edit = false               absent\n\
  selection = \"Edge\"         une liste qui le contient";

fn context_text(c: &AppContext) -> String {
    if c.is_empty() {
        return String::new();
    }
    toml::to_string(c).unwrap_or_default().trim_end().to_owned()
}

fn parse_context(text: &str) -> Result<AppContext, String> {
    toml::from_str::<AppContext>(text).map_err(|e| {
        let msg = e.message().to_owned();
        format!("Conditions illisibles : {msg}")
    })
}

/// State of the icon of a web key's site, and a button to download it again.
fn favicon_row(ui: &mut Ui, favicons: &deckoder_engine::Favicons, url: &str) {
    use deckoder_engine::FaviconStatus;
    let status = favicons.status(url);
    let fetching = status == FaviconStatus::Fetching;
    if ui
        .add_enabled(!fetching, egui::Button::new("Rafraîchir"))
        .on_hover_text(
            "Télécharge de nouveau l'icône du site.\n\
             Elle s'affiche quand la touche n'a pas d'icône à elle.",
        )
        .clicked()
    {
        favicons.refresh(url);
    }
    match status {
        FaviconStatus::Fetching => {
            ui.spinner();
        }
        FaviconStatus::Ready(path) => {
            ui.weak("trouvée").on_hover_text(path.display().to_string());
        }
        FaviconStatus::Failed(e) => {
            ui.colored_label(ui.visuals().warn_fg_color, "introuvable")
                .on_hover_text(e);
        }
        FaviconStatus::None => {}
    }
}

/// A command line edited as text. The text being typed is kept apart from the
/// list, read again at each change: a trailing space or an open quote stay
/// while the field has the focus.
fn args_edit(ui: &mut Ui, args: &mut Vec<String>, hint: &str) -> egui::Response {
    // Follows the field's own id: unique, and stable while it has the focus.
    let id = ui.next_auto_id().with("args-text");
    let mut text = ui
        .data(|d| d.get_temp::<String>(id))
        .unwrap_or_else(|| join_args(args));
    let r = ui
        .add(
            TextEdit::singleline(&mut text)
                .hint_text(hint)
                .desired_width(ui.available_width()),
        )
        .text_menu();
    if r.changed() {
        let list = split_args(&text);
        if list != *args {
            *args = list;
        }
    }
    if r.has_focus() {
        ui.data_mut(|d| d.insert_temp(id, text));
    } else {
        ui.data_mut(|d| d.remove::<String>(id));
    }
    r
}

/// A browser command, `firefox -P default`; the URL is added after it.
fn browser_field(ui: &mut Ui, browser: &mut Vec<String>, default: &str) {
    args_edit(ui, browser, default).on_hover_text(
        "Programme et arguments qui ouvrent les pages web, l'adresse en dernier.\n\
         Un profil Firefox : firefox -P nom ; vide : "
            .to_owned()
            + default,
    );
}

fn volume_change_editor(ui: &mut Ui, change: &mut VolumeChange) {
    #[derive(PartialEq, Clone, Copy)]
    enum K {
        Up,
        Down,
        Set,
        Mute,
        Unmute,
        Toggle,
    }
    let (mut k, n) = match *change {
        VolumeChange::Up(n) => (K::Up, n),
        VolumeChange::Down(n) => (K::Down, n),
        VolumeChange::Set(n) => (K::Set, n),
        VolumeChange::Mute => (K::Mute, 5),
        VolumeChange::Unmute => (K::Unmute, 5),
        VolumeChange::ToggleMute => (K::Toggle, 5),
    };
    let mut n = n as i32;
    row(ui, "Changement", |ui| {
        ComboBox::from_id_salt("volume-change")
            .selected_text(match k {
                K::Up => "Monter",
                K::Down => "Baisser",
                K::Set => "Régler à",
                K::Mute => "Couper",
                K::Unmute => "Rétablir",
                K::Toggle => "Couper / rétablir",
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut k, K::Up, "Monter");
                ui.selectable_value(&mut k, K::Down, "Baisser");
                ui.selectable_value(&mut k, K::Set, "Régler à");
                ui.selectable_value(&mut k, K::Toggle, "Couper / rétablir");
                ui.selectable_value(&mut k, K::Mute, "Couper");
                ui.selectable_value(&mut k, K::Unmute, "Rétablir");
            });
        if matches!(k, K::Up | K::Down | K::Set) {
            ui.add(egui::DragValue::new(&mut n).range(0..=100).suffix(" %"));
        }
    });
    let n = n.clamp(0, 100) as u8;
    *change = match k {
        K::Up => VolumeChange::Up(n),
        K::Down => VolumeChange::Down(n),
        K::Set => VolumeChange::Set(n),
        K::Mute => VolumeChange::Mute,
        K::Unmute => VolumeChange::Unmute,
        K::Toggle => VolumeChange::ToggleMute,
    };
}

pub fn active_editor(ui: &mut Ui, button: &mut Button, cx: &Context) {
    let mut on = button.active.is_some();
    if ui
        .checkbox(&mut on, "Mettre en avant quand un calque est visible")
        .changed()
    {
        button.active = on.then(|| {
            let when = match &button.action {
                Some(Action::Layer { layer, .. }) => layer.clone(),
                _ => cx.layers.first().cloned().unwrap_or_default(),
            };
            ActiveStyle {
                when,
                style: Appearance {
                    icon_scale: Some(0.8),
                    background: Some(Color::rgb(0x1d, 0x2b, 0x3a)),
                    ..Default::default()
                },
            }
        });
    }
    if let Some(active) = &mut button.active {
        row(ui, "Calque", |ui| {
            layer_combo(ui, "active-when", &mut active.when, cx.layers)
        });
        let base = button.appearance.clone();
        let d = cx.defaults.overlay(&base);
        opt_slider(
            ui,
            "Taille icône",
            &mut active.style.icon_scale,
            d.icon_scale.unwrap_or(0.8),
            0.1..=1.0,
        );
        opt_color(
            ui,
            "Fond",
            &mut active.style.background,
            d.background.unwrap_or(Color::BLACK),
        );
        opt_color(
            ui,
            "Couleur texte",
            &mut active.style.text_color,
            d.text_color.unwrap_or(Color::WHITE),
        );
    }
}

/// Comma-separated list of applications; the text being typed is kept apart
/// from the list so that "kate, " survives until the next name is typed.
/// Returns the new list when it changed.
pub fn focus_editor(ui: &mut Ui, layer: &str, focus: &[String]) -> Option<Vec<String>> {
    let id = ui.make_persistent_id(("layer-focus", layer));
    let joined = focus.join(", ");
    let mut text = ui.data(|d| d.get_temp::<String>(id)).unwrap_or(joined);
    let mut out = None;
    row(ui, "Applications", |ui| {
        let r = ui
            .add(
                TextEdit::singleline(&mut text)
                    .hint_text("kate, org.kde.dolphin…")
                    .desired_width(ui.available_width()),
            )
            .text_menu()
            .on_hover_text(
                "Le calque s'affiche quand une fenêtre de ces applications prend le focus, \
                 et se cache quand elle le perd. Nom de classe ou d'entrée de bureau.",
            );
        if r.changed() {
            let list: Vec<String> = text
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            if list != focus {
                out = Some(list);
            }
        }
        if r.has_focus() {
            ui.data_mut(|d| d.insert_temp(id, text.clone()));
        } else {
            ui.data_mut(|d| d.remove::<String>(id));
        }
    });
    out
}

/// Profile-wide settings: brightness and default style.
pub fn settings_editor(ui: &mut Ui, s: &mut DeckSettings) {
    row(ui, "Luminosité", |ui| {
        ui.add(Slider::new(&mut s.brightness, 0..=100).suffix(" %"));
    });
    row(ui, "Verrouillé", |ui| {
        ui.add(Slider::new(&mut s.lock_brightness, 0..=100).suffix(" %"))
            .on_hover_text(
                "Luminosité pendant le verrouillage de session ; les touches sont alors inactives",
            );
    });
    row(ui, "Clavier", |ui| {
        ui.add(
            TextEdit::singleline(&mut s.keyboard.layout)
                .hint_text("auto")
                .desired_width(60.0),
        )
        .text_menu()
        .on_hover_text("Disposition XKB (fr, us, de…) ; vide : celle du bureau");
        ui.add(
            TextEdit::singleline(&mut s.keyboard.variant)
                .hint_text("variante")
                .desired_width(ui.available_width()),
        )
        .text_menu();
    });
    row(ui, "Navigateur", |ui| {
        browser_field(ui, &mut s.browser, "celui du bureau")
    });
    row(ui, "LUT", |ui| {
        ui.add(
            TextEdit::singleline(&mut s.render.lut)
                .hint_text("aucune (fichier .cube)")
                .desired_width(ui.available_width()),
        )
        .text_menu()
        .on_hover_text(
            "Correction de couleur de l'écran du deck, relative au profil.\n\
             Appliquée par le démon seulement : l'aperçu reste en couleurs d'écran de PC.",
        );
    });
    row(ui, "ClearType", |ui| {
        let mut on = s.render.cleartype.is_some();
        if ui
            .checkbox(&mut on, "")
            .on_hover_text("Rendu sous-pixel accordé à l'écran du Stream Deck XL ; démon seulement")
            .changed()
        {
            s.render.cleartype = on.then(Default::default);
        }
        if let Some(ct) = &mut s.render.cleartype {
            ui.label("flou");
            ui.add(
                egui::DragValue::new(&mut ct.blur)
                    .range(0.0..=4.0)
                    .speed(0.05),
            );
            ui.add(
                TextEdit::singleline(&mut ct.kernel)
                    .hint_text("motif XL")
                    .desired_width(ui.available_width()),
            )
            .text_menu()
            .on_hover_text("Image du motif sous-pixel à l'échelle ×3 ; vide : celui du XL");
        }
    });
    row(ui, "Coins", |ui| {
        ui.add(Slider::new(&mut s.render.corner_radius, 0.0..=0.5).fixed_decimals(2));
    });
    ui.separator();
    ui.label(RichText::new("Style par défaut des touches").strong());
    let st = &mut s.style;
    opt_color(ui, "Fond", &mut st.background, Color::BLACK);
    opt_color(ui, "Couleur texte", &mut st.text_color, Color::WHITE);
    opt_slider(ui, "Taille texte", &mut st.text_size, 0.2, 0.05..=0.5);
    opt_slider(ui, "Taille icône", &mut st.icon_scale, 0.8, 0.1..=1.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    // egui records widget labels, which these tests click by, only with
    // debug assertions (`Style::debug` does not exist without them).
    #[cfg(debug_assertions)]
    /// A right click on a field opens the menu, and Coller asks the platform to
    /// paste into that field, as Ctrl+V does.
    #[test]
    fn right_click_menu_pastes_into_the_field() {
        use egui::{Event, PointerButton, Pos2, ViewportCommand, ViewportId};
        let ctx = egui::Context::default();
        // Records the widgets' labels, so the menu entry can be found by name.
        ctx.all_styles_mut(|s| s.debug.show_interactive_widgets = true);
        let mut text = String::from("abc");
        let mut frame = |events: Vec<Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(400.0, 300.0),
                )),
                events,
                ..Default::default()
            };
            let mut field = egui::Rect::NOTHING;
            let mut out = ctx.run_ui(input, |ui| {
                field = ui.add(TextEdit::singleline(&mut text)).text_menu().rect;
            });
            out.textures_delta.clear();
            (
                field,
                out.viewport_output[&ViewportId::ROOT].commands.clone(),
            )
        };
        let click = |pos: Pos2, button: PointerButton| {
            [true, false].map(|pressed| Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: Default::default(),
            })
        };
        let (field, _) = frame(vec![]);
        let [down, up] = click(field.center(), PointerButton::Secondary);
        frame(vec![Event::PointerMoved(field.center()), down]);
        frame(vec![up]);
        frame(vec![]);
        let paste = ctx.viewport(|v| {
            v.prev_pass
                .widgets
                .layers()
                .find_map(|(_, widgets)| {
                    widgets.iter().find(|w| {
                        v.prev_pass
                            .widgets
                            .info(w.id)
                            .and_then(|i| i.label.as_deref())
                            == Some("Coller Ctrl+V")
                    })
                })
                .map(|w| w.rect.center())
        });
        let paste = paste.expect("le menu montre Coller");
        let [down, up] = click(paste, PointerButton::Primary);
        frame(vec![Event::PointerMoved(paste), down]);
        let (_, commands) = frame(vec![up]);
        assert!(
            commands
                .iter()
                .any(|c| matches!(c, ViewportCommand::RequestPaste)),
            "{commands:?}"
        );
        // The platform answers with the clipboard's text, which goes to the field.
        frame(vec![Event::Paste("xyz".into())]);
        assert!(text.contains("xyz"), "{text}");
    }

    /// Typing arguments keeps the text as typed: the space after a word, and an
    /// open quote, are still there at the next frame.
    #[test]
    fn argument_text_survives_typing() {
        use egui::{Event, PointerButton, Pos2};
        let ctx = egui::Context::default();
        let mut args: Vec<String> = Vec::new();
        let mut frame = |events: Vec<Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    egui::vec2(400.0, 300.0),
                )),
                events,
                ..Default::default()
            };
            let mut field = egui::Rect::NOTHING;
            let mut out = ctx.run_ui(input, |ui| {
                field = args_edit(ui, &mut args, "").rect;
            });
            out.textures_delta.clear();
            field
        };
        let field = frame(vec![]);
        let button = |pressed| Event::PointerButton {
            pos: field.center(),
            button: PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(vec![Event::PointerMoved(field.center()), button(true)]);
        frame(vec![button(false)]);
        for typed in ["firefox", " ", "-P", " \"mon", " pro", "fil\""] {
            frame(vec![Event::Text(typed.into())]);
        }
        frame(vec![]);
        drop(frame);
        assert_eq!(args, ["firefox", "-P", "mon profil"]);
    }

    /// The inspector, in a resizable side panel, keeps its width. A field sized
    /// "available width minus the button" overflowed by a few pixels, and the
    /// panel grew each frame until it filled the window.
    #[test]
    fn inspector_keeps_its_width() {
        let layers = vec!["Main".to_string(), "Dev".to_string()];
        let defaults = Appearance::default();
        let dir = std::path::PathBuf::from("/nonexistent");
        let mut button = Button {
            appearance: Appearance {
                icon: Some("icons/un-nom-assez-long.svg".into()),
                text: Some("LBM".into()),
                ..Default::default()
            },
            // Every step kind, so that each of their fields is drawn.
            action: Some(Action::Sequence {
                actions: vec![
                    Action::Launch {
                        program: "code".into(),
                        args: vec!["~/dev/lbm".into()],
                        mode: LaunchMode::Single,
                        working_dir: None,
                    },
                    Action::Wait { seconds: 1.5 },
                    Action::Open {
                        target: "https://example.org/un/chemin/assez/long".into(),
                        browser: vec!["firefox".into(), "-P".into(), "vpn".into()],
                    },
                    Action::Layer {
                        op: LayerOp::Show,
                        layer: "Main".into(),
                    },
                    Action::UnstackTo {
                        layer: "Main".into(),
                        included: true,
                    },
                    Action::Keys {
                        keys: "ctrl+shift+p".into(),
                    },
                    Action::Type {
                        text: "Bonjour".into(),
                    },
                    Action::Volume {
                        device: AudioDevice::Output,
                        change: VolumeChange::Up(5),
                    },
                    Action::App {
                        app: "freecad".into(),
                        command: "Sketcher_CreateLine".into(),
                        args: [("n".to_string(), deckoder_model::ContextValue::Int(2))].into(),
                    },
                ],
            }),
            ..Default::default()
        };
        let mut settings = DeckSettings::default();
        let apps = vec![AppSummary {
            app: "freecad".into(),
            commands: vec![deckoder_model::AppCommand {
                id: "Sketcher_CreateLine".into(),
                label: "Ligne avec un libellé un peu long".into(),
                enabled: true,
                ..Default::default()
            }],
            context: toml::from_str(r#"workbench = "SketcherWorkbench""#).unwrap(),
            ..Default::default()
        }];
        let mut context: AppContext = toml::from_str(
            r#"app = "freecad"
edit = true"#,
        )
        .unwrap();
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
                let cx = Context {
                    layers: &layers,
                    defaults: &defaults,
                    profile_dir: &dir,
                    favicons: None,
                    apps: &apps,
                };
                let r = egui::Panel::right("inspector")
                    .resizable(true)
                    .default_size(360.0)
                    .show(ui, |ui| {
                        let mut status = None;
                        appearance_editor(ui, &mut button.appearance, &cx, &mut status);
                        action_editor(ui, &mut button.action, &cx);
                        active_editor(ui, &mut button, &cx);
                        settings_editor(ui, &mut settings);
                        focus_editor(ui, "Esquisse", &["freecad".into()]);
                        if let Some(c) = context_editor(ui, "Esquisse", &context, &apps) {
                            context = c;
                        }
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
}
