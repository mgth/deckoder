//! Inspector widgets: optional values, appearance, actions.

use std::path::Path;

use deckoder_model::{
    Action, ActiveStyle, Appearance, Button, Color, DeckSettings, LaunchMode, LayerOp, TextPosition,
};
use egui::{Color32, ComboBox, RichText, Slider, TextEdit, Ui};

use crate::drop::{import_icon, join_args, split_args};

/// What the inspector needs besides the button itself.
pub struct Context<'a> {
    pub layers: &'a [String],
    /// Profile-wide style, shown where the button leaves a value unset.
    pub defaults: &'a Appearance,
    pub profile_dir: &'a Path,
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
    Sequence,
}

fn kind_of(a: &Option<Action>) -> Kind {
    match a {
        None => Kind::None,
        Some(Action::Launch { .. }) => Kind::Launch,
        Some(Action::Open { .. }) => Kind::Open,
        Some(Action::Layer { .. }) => Kind::Layer,
        Some(Action::UnstackTo { .. }) => Kind::UnstackTo,
        Some(Action::Sequence { .. }) => Kind::Sequence,
    }
}

fn kind_label(k: Kind) -> &'static str {
    match k {
        Kind::None => "Aucune",
        Kind::Launch => "Lancer un programme",
        Kind::Open => "Ouvrir une URL ou un fichier",
        Kind::Layer => "Afficher / cacher un calque",
        Kind::UnstackTo => "Revenir à un calque",
        Kind::Sequence => "Séquence",
    }
}

pub fn action_editor(ui: &mut Ui, action: &mut Option<Action>, cx: &Context) {
    let first_layer = cx.layers.first().cloned().unwrap_or_default();
    let current = kind_of(action);
    let mut kind = current;
    row(ui, "Action", |ui| {
        ComboBox::from_id_salt("action-kind")
            .selected_text(kind_label(kind))
            .width(200.0)
            .show_ui(ui, |ui| {
                for k in [
                    Kind::None,
                    Kind::Launch,
                    Kind::Open,
                    Kind::Layer,
                    Kind::UnstackTo,
                ] {
                    ui.selectable_value(&mut kind, k, kind_label(k));
                }
            });
    });
    if kind != current {
        *action = match kind {
            Kind::None | Kind::Sequence => None,
            Kind::Launch => Some(Action::Launch {
                program: String::new(),
                args: vec![],
                mode: LaunchMode::Single,
                working_dir: None,
            }),
            Kind::Open => Some(Action::Open {
                target: String::new(),
            }),
            Kind::Layer => Some(Action::Layer {
                op: LayerOp::Toggle,
                layer: first_layer.clone(),
            }),
            Kind::UnstackTo => Some(Action::UnstackTo {
                layer: first_layer.clone(),
                included: false,
            }),
        };
    }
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
                    );
                });
                if pick && let Some(f) = rfd::FileDialog::new().pick_file() {
                    *program = f.to_string_lossy().into_owned();
                }
            });
            row(ui, "Arguments", |ui| {
                let mut s = join_args(args);
                if ui
                    .add(TextEdit::singleline(&mut s).desired_width(ui.available_width()))
                    .on_hover_text(
                        "Séparés par des espaces ; \"guillemets\" pour un argument avec espaces",
                    )
                    .changed()
                {
                    *args = split_args(&s);
                }
            });
            row(ui, "Instance", |ui| {
                for (v, label, tip) in [
                    (
                        LaunchMode::Single,
                        "Unique",
                        "Ne lance pas une seconde instance",
                    ),
                    (
                        LaunchMode::Toggle,
                        "Bascule",
                        "Unique ; la remet en arrière-plan si elle est devant (étape 4)",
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
        Some(Action::Open { target }) => {
            row(ui, "Cible", |ui| {
                ui.add(
                    TextEdit::singleline(target)
                        .hint_text("https://… ou chemin de fichier")
                        .desired_width(ui.available_width()),
                );
            });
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
        Some(Action::Sequence { actions }) => {
            ui.label(format!(
                "Séquence de {} actions : à modifier dans le fichier du calque.",
                actions.len()
            ));
        }
    }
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

/// Profile-wide settings: brightness and default style.
pub fn settings_editor(ui: &mut Ui, s: &mut DeckSettings) {
    row(ui, "Luminosité", |ui| {
        ui.add(Slider::new(&mut s.brightness, 0..=100).suffix(" %"));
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
            action: Some(Action::Launch {
                program: "code".into(),
                args: vec!["~/dev/lbm".into()],
                mode: LaunchMode::Single,
                working_dir: None,
            }),
            ..Default::default()
        };
        let mut settings = DeckSettings::default();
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
