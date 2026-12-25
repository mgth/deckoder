//! Layers and buttons.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{Action, AppContext, Appearance, Color, Pos, Zone};

/// A key definition inside a layer.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "RawButton", into = "RawButton")]
pub struct Button {
    pub appearance: Appearance,
    pub action: Option<Action>,
    /// Style applied on top of `appearance` while a given layer is visible, e.g. to
    /// highlight the menu entry of the layer currently shown.
    pub active: Option<ActiveStyle>,
    /// Luau script driving the key: the stem of a file in `scripts/`.
    pub script: Option<String>,
    /// Values handed to the script as `key.params`.
    pub params: BTreeMap<String, toml::Value>,
    /// Entries of the button's table, and of its `active` table, that the model
    /// does not read: they go with the button when it is moved, copied or
    /// swapped, and a save writes them back.
    pub unknown: UnknownKeys,
}

/// Entries of a button that the model does not read (written by a newer
/// version, or by hand), kept as they are.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UnknownKeys {
    button: toml::Table,
    active: toml::Table,
}

impl UnknownKeys {
    pub fn is_empty(&self) -> bool {
        self.button.is_empty() && self.active.is_empty()
    }

    /// Names of the unknown entries, `active.` before those of the active style.
    pub fn names(&self) -> Vec<String> {
        let active = self.active.keys().map(|k| format!("active.{k}"));
        self.button.keys().cloned().chain(active).collect()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ActiveStyle {
    /// Name of the layer whose visibility activates this style.
    pub when: String,
    #[serde(flatten)]
    pub style: Appearance,
}

/// How a button is written in a file.
#[derive(Serialize, Deserialize)]
struct RawButton {
    #[serde(flatten)]
    appearance: Appearance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    action: Option<Action>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active: Option<RawActive>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    script: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    params: BTreeMap<String, toml::Value>,
    /// Must come after the other flattened field, which takes its keys first.
    #[serde(flatten)]
    unknown: Rest,
}

#[derive(Serialize, Deserialize)]
struct RawActive {
    when: String,
    #[serde(flatten)]
    style: Appearance,
    #[serde(flatten)]
    unknown: Rest,
}

impl From<RawButton> for Button {
    fn from(raw: RawButton) -> Self {
        let (active, active_unknown) = match raw.active {
            Some(a) => (
                Some(ActiveStyle {
                    when: a.when,
                    style: a.style,
                }),
                a.unknown.0,
            ),
            None => (None, toml::Table::new()),
        };
        Button {
            appearance: raw.appearance,
            action: raw.action,
            active,
            script: raw.script,
            params: raw.params,
            unknown: UnknownKeys {
                button: raw.unknown.0,
                active: active_unknown,
            },
        }
    }
}

impl From<Button> for RawButton {
    fn from(b: Button) -> Self {
        let UnknownKeys { button, active } = b.unknown;
        RawButton {
            appearance: b.appearance,
            action: b.action,
            active: b.active.map(|a| RawActive {
                when: a.when,
                style: a.style,
                unknown: Rest(active),
            }),
            script: b.script,
            params: b.params,
            unknown: Rest(button),
        }
    }
}

/// The entries of a table left over by the other fields. A value that TOML
/// cannot hold (a generator's Lua `null`, say) is dropped, as it was when
/// unknown entries were ignored, instead of failing the whole layer.
#[derive(Default, Serialize)]
#[serde(transparent)]
struct Rest(toml::Table);

impl<'de> Deserialize<'de> for Rest {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        /// A key or value kept only if it converts.
        struct Lenient<T>(Option<T>);
        impl<'de, T: Deserialize<'de>> Deserialize<'de> for Lenient<T> {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                Ok(Lenient(T::deserialize(d).ok()))
            }
        }
        struct Entries;
        impl<'de> serde::de::Visitor<'de> for Entries {
            type Value = Rest;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a table")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Rest, A::Error> {
                let mut rest = toml::Table::new();
                while let Some(Lenient(key)) = map.next_key::<Lenient<String>>()? {
                    let Lenient(value) = map.next_value::<Lenient<toml::Value>>()?;
                    if let (Some(k), Some(v)) = (key, value) {
                        rest.insert(k, v);
                    }
                }
                Ok(Rest(rest))
            }
        }
        d.deserialize_map(Entries)
    }
}

/// One layer: a sparse grid of buttons plus zones it covers even where it has no
/// button. A layer hides the layers below it only where it has a button or a fill
/// zone; elsewhere it is transparent.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Layer {
    /// Name of the layer: the stem of its file name. Not stored in the file.
    #[serde(skip)]
    pub name: String,
    /// Produced by a script (`layers/<name>.luau`) rather than written in a
    /// TOML file: its content comes from the engine, and it is never saved.
    #[serde(skip)]
    pub generated: bool,
    /// Zones this layer covers (Automation's `Fill`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fill: Vec<Zone>,
    /// Colour of the covered keys that have no button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<Color>,
    /// Applications whose window shows this layer while it has the focus
    /// (window class or desktop entry: `kate`, `org.kde.dolphin`, `firefox`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub focus: Vec<String>,
    /// Conditions on the state of the focused application, as its Deckoder
    /// plugin reports it: `{ app = "freecad", workbench = "SketcherWorkbench" }`.
    /// The layer shows while they hold (and `focus`, if set, too), and hides
    /// when they stop holding. See [`crate::context_matches`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub context: AppContext,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub buttons: BTreeMap<Pos, Button>,
}

impl Layer {
    /// Whether the layer follows the focused application: it has a `focus` or
    /// a `context`.
    pub fn follows_focus(&self) -> bool {
        !self.focus.is_empty() || !self.context.is_empty()
    }

    /// How narrow its focus conditions are: among the layers shown together,
    /// the narrowest go on top. First the number of conditions (`focus` counts
    /// for one), then those on the context: with as many conditions, a layer
    /// on what the application does is narrower than one on its window, since
    /// it also needs the plugin.
    pub fn focus_specificity(&self) -> (usize, usize) {
        (
            usize::from(!self.focus.is_empty()) + self.context.len(),
            self.context.len(),
        )
    }

    /// Whether this layer hides what is below it at `pos`.
    pub fn covers(&self, pos: Pos) -> bool {
        self.buttons.contains_key(&pos) || self.fill.iter().any(|z| z.contains(pos))
    }

    /// Whether `pos` is in one of the fill zones.
    pub fn is_filled(&self, pos: Pos) -> bool {
        self.fill.iter().any(|z| z.contains(pos))
    }

    /// Every key of the fill zones.
    pub fn fill_cells(&self) -> BTreeSet<Pos> {
        let mut cells = BTreeSet::new();
        for z in &self.fill {
            for row in z.from.row..=z.to.row {
                for col in z.from.col..=z.to.col {
                    cells.insert(Pos::new(row, col));
                }
            }
        }
        cells
    }

    /// Adds or removes `pos` from the fill, rewriting the zones as few rectangles.
    pub fn set_filled(&mut self, pos: Pos, filled: bool) {
        let mut cells = self.fill_cells();
        let changed = if filled {
            cells.insert(pos)
        } else {
            cells.remove(&pos)
        };
        if changed {
            self.fill = zones_of(&cells);
        }
    }
}

/// Splits a set of keys into rectangles: runs of consecutive keys in each row, then
/// identical runs of consecutive rows merged.
fn zones_of(cells: &BTreeSet<Pos>) -> Vec<Zone> {
    let mut runs: Vec<Zone> = Vec::new();
    for &p in cells {
        match runs.last_mut() {
            Some(z) if z.to.row == p.row && z.to.col + 1 == p.col => z.to.col = p.col,
            _ => runs.push(Zone::new(p, p)),
        }
    }
    let mut zones: Vec<Zone> = Vec::new();
    for run in runs {
        let above = zones.iter_mut().find(|z| {
            z.to.row + 1 == run.from.row && z.from.col == run.from.col && z.to.col == run.to.col
        });
        match above {
            Some(z) => z.to.row = run.to.row,
            None => zones.push(run),
        }
    }
    zones
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LayerOp, TextPosition};

    #[test]
    fn parses_a_layer_file() {
        let src = r##"
            fill = ["2,1-2,8"]
            background = "#101010"

            [buttons."2,1"]
            icon = "code"
            text = "LBM"
            text_position = "bottom"
            action = { type = "launch", program = "code", args = ["~/dev/lbm"] }

            [buttons."4,2"]
            icon = "icons/dev.svg"
            icon_scale = 0.5
            action = { type = "layer", op = "show", layer = "Dev" }
            active = { when = "Dev", icon_scale = 0.8 }
        "##;
        let layer: Layer = toml::from_str(src).unwrap();
        assert!(layer.covers(Pos::new(1, 7)));
        assert!(layer.covers(Pos::new(3, 1)));
        assert!(!layer.covers(Pos::new(0, 0)));

        let lbm = &layer.buttons[&Pos::new(1, 0)];
        assert_eq!(lbm.appearance.text_position, Some(TextPosition::Bottom));
        assert!(matches!(lbm.action, Some(Action::Launch { .. })));

        let dev = &layer.buttons[&Pos::new(3, 1)];
        assert_eq!(dev.appearance.icon_scale, Some(0.5));
        let active = dev.active.as_ref().unwrap();
        assert_eq!(active.when, "Dev");
        assert_eq!(active.style.icon_scale, Some(0.8));
        assert_eq!(
            dev.action,
            Some(Action::Layer {
                op: LayerOp::Show,
                layer: "Dev".into()
            })
        );
    }

    #[test]
    fn roundtrips_through_toml() {
        let mut layer = Layer::default();
        layer.fill.push("1,1-3,8".parse().unwrap());
        layer.buttons.insert(
            Pos::new(0, 1),
            Button {
                appearance: Appearance {
                    icon: Some("firefox".into()),
                    ..Default::default()
                },
                action: Some(Action::Open {
                    target: "https://example.org".into(),
                    browser: vec![],
                }),
                ..Default::default()
            },
        );
        layer.context = toml::from_str(
            r#"app = "freecad"
            edit = true
            workbench = ["A", "B"]"#,
        )
        .unwrap();
        let text = toml::to_string(&layer).unwrap();
        let back: Layer = toml::from_str(&text).unwrap();
        assert_eq!(back, layer);
        // Saved as the editor saves it, comments kept.
        let original = "# Esquisses.\n[context]\napp = \"freecad\" # l'appli\n";
        let saved = crate::layer_to_toml(&layer, Some(original));
        assert!(saved.contains("# l'appli"), "{saved}");
        assert_eq!(toml::from_str::<Layer>(&saved).unwrap(), layer);
    }
}
