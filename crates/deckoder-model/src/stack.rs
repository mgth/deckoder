//! The layer stack and the compositor.
//!
//! Every layer of the profile has a place in the stack, visible or not. For each key
//! the compositor walks the visible layers from the top down and stops at the first
//! one that covers the key, with a button or a fill zone.

use std::collections::HashSet;

use crate::{Appearance, Button, Color, Layer, LayerOp, Pos, Profile};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LayerStack {
    /// Layer names from bottom to top.
    order: Vec<String>,
    visible: HashSet<String>,
}

/// What a key shows once the stack is composed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cell<'a> {
    /// No visible layer covers the key.
    Empty,
    /// A fill zone without a button.
    Blank { layer: &'a Layer },
    Button {
        layer: &'a Layer,
        button: &'a Button,
    },
}

impl LayerStack {
    /// Initial stack of a profile: the layers of `stack` visible in that order, on
    /// top of all the others, hidden. Exclusive groups apply as if the layers were
    /// shown one after the other: of two layers of a group, the higher one stays.
    pub fn new(profile: &Profile) -> Self {
        let mut s = Self::default();
        s.sync_with(profile);
        for name in &profile.settings.stack {
            s.show(profile, name);
        }
        s
    }

    /// Adapts the stack to a reloaded profile: forgets removed layers, adds new ones
    /// hidden at the bottom, keeps the order and visibility of the others. Where
    /// several visible layers now share an exclusive group, the highest one stays.
    pub fn sync_with(&mut self, profile: &Profile) {
        self.order.retain(|n| profile.layers.contains_key(n));
        self.visible.retain(|n| profile.layers.contains_key(n));
        let known: HashSet<String> = self.order.iter().cloned().collect();
        let new: Vec<String> = profile
            .layers
            .keys()
            .filter(|n| !known.contains(*n))
            .cloned()
            .collect();
        self.order.splice(0..0, new);
        self.apply_groups(profile);
    }

    /// Hides every visible layer below another visible layer of the same group.
    fn apply_groups(&mut self, profile: &Profile) {
        let mut seen: HashSet<String> = HashSet::new();
        let mut hidden = Vec::new();
        for name in self
            .order
            .iter()
            .rev()
            .filter(|n| self.visible.contains(*n))
        {
            if profile.groups_of(name).any(|members| {
                members
                    .iter()
                    .any(|m| m != name && seen.contains(m.as_str()))
            }) {
                hidden.push(name.clone());
            } else {
                seen.insert(name.clone());
            }
        }
        for name in hidden {
            self.visible.remove(&name);
        }
    }

    /// Layer names from bottom to top.
    pub fn order(&self) -> &[String] {
        &self.order
    }

    /// Visible layers, from bottom to top.
    pub fn visible(&self) -> Vec<String> {
        self.order
            .iter()
            .filter(|n| self.visible.contains(*n))
            .cloned()
            .collect()
    }

    /// Takes the order and visibility reported by another engine (the daemon), for
    /// the layers this profile knows.
    pub fn restore(&mut self, profile: &Profile, order: &[String], visible: &[String]) {
        let mut next: Vec<String> = order
            .iter()
            .filter(|n| profile.layers.contains_key(*n))
            .cloned()
            .collect();
        let missing: Vec<String> = self
            .order
            .iter()
            .filter(|n| !next.contains(n))
            .cloned()
            .collect();
        next.splice(0..0, missing);
        self.order = next;
        self.visible = visible
            .iter()
            .filter(|n| profile.layers.contains_key(*n))
            .cloned()
            .collect();
    }

    pub fn is_visible(&self, name: &str) -> bool {
        self.visible.contains(name)
    }

    pub fn apply(&mut self, profile: &Profile, op: LayerOp, name: &str) {
        match op {
            LayerOp::Show => self.show(profile, name),
            LayerOp::Hide => self.hide(name),
            LayerOp::Toggle if self.is_visible(name) => self.hide(name),
            LayerOp::Toggle => self.show(profile, name),
        }
    }

    /// Brings `name` to the top and makes it visible; hides the other layers of its
    /// exclusive groups.
    pub fn show(&mut self, profile: &Profile, name: &str) {
        if !profile.layers.contains_key(name) {
            return;
        }
        for members in profile.groups_of(name) {
            for other in members.iter().filter(|m| *m != name) {
                self.visible.remove(other);
            }
        }
        self.show_raw(name);
    }

    /// Brings a visible layer to the top, without touching its groups; does
    /// nothing to a hidden one.
    pub fn raise(&mut self, name: &str) {
        if self.is_visible(name) {
            self.show_raw(name);
        }
    }

    fn show_raw(&mut self, name: &str) {
        let Some(i) = self.order.iter().position(|n| n == name) else {
            return;
        };
        let n = self.order.remove(i);
        self.order.push(n);
        self.visible.insert(name.to_owned());
    }

    pub fn hide(&mut self, name: &str) {
        self.visible.remove(name);
    }

    /// Hides every layer above `name`, and `name` too if `included`.
    pub fn unstack_to(&mut self, name: &str, included: bool) {
        let Some(i) = self.order.iter().position(|n| n == name) else {
            return;
        };
        let from = if included { i } else { i + 1 };
        for n in &self.order[from..] {
            self.visible.remove(n);
        }
    }

    /// What `pos` shows.
    pub fn resolve<'a>(&self, profile: &'a Profile, pos: Pos) -> Cell<'a> {
        for name in self
            .order
            .iter()
            .rev()
            .filter(|n| self.visible.contains(*n))
        {
            let Some(layer) = profile.layers.get(name) else {
                continue;
            };
            if let Some(button) = layer.buttons.get(&pos) {
                return Cell::Button { layer, button };
            }
            if layer.fill.iter().any(|z| z.contains(pos)) {
                return Cell::Blank { layer };
            }
        }
        Cell::Empty
    }

    /// Final appearance of `pos`: profile style, then the button, then its active
    /// style if its layer is visible. `None` for a key nothing covers.
    pub fn appearance(&self, profile: &Profile, pos: Pos) -> Option<Appearance> {
        let style = &profile.settings.style;
        match self.resolve(profile, pos) {
            Cell::Empty => None,
            Cell::Blank { layer } => Some(Appearance {
                background: layer.background.or(style.background).or(Some(Color::BLACK)),
                ..Default::default()
            }),
            Cell::Button { button, .. } => {
                let mut a = style.overlay(&button.appearance);
                if let Some(active) = &button.active
                    && self.is_visible(&active.when)
                {
                    a = a.overlay(&active.style);
                }
                Some(a)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, DeckSettings};
    use std::collections::BTreeMap;

    fn layer(name: &str, fill: &[&str], buttons: &[&str]) -> Layer {
        Layer {
            name: name.into(),
            fill: fill.iter().map(|z| z.parse().unwrap()).collect(),
            background: None,
            focus: vec![],
            context: Default::default(),
            generated: false,
            buttons: buttons
                .iter()
                .map(|p| {
                    (
                        p.parse().unwrap(),
                        Button {
                            appearance: Appearance {
                                text: Some(format!("{name}@{p}")),
                                ..Default::default()
                            },
                            ..Default::default()
                        },
                    )
                })
                .collect(),
        }
    }

    /// Automation's layout: Main on rows 1–3, Menu on row 4, Dev and Gfx over row 2.
    fn profile() -> Profile {
        let layers = [
            layer("Main", &["1,1-3,8"], &["1,1", "2,1"]),
            layer("Menu", &["4,1-4,8"], &["4,1", "4,2"]),
            layer("Dev", &["2,1-2,8"], &["2,3"]),
            layer("Gfx", &["2,1-2,8"], &["2,4"]),
        ];
        let mut groups = BTreeMap::new();
        groups.insert("menu".into(), vec!["Dev".into(), "Gfx".into()]);
        Profile {
            dir: ".".into(),
            settings: DeckSettings {
                stack: vec!["Main".into(), "Menu".into()],
                groups,
                ..Default::default()
            },
            layers: layers.into_iter().map(|l| (l.name.clone(), l)).collect(),
        }
    }

    fn text(stack: &LayerStack, p: &Profile, pos: &str) -> Option<String> {
        match stack.resolve(p, pos.parse().unwrap()) {
            Cell::Button { button, .. } => button.appearance.text.clone(),
            Cell::Blank { layer } => Some(format!("{}:blank", layer.name)),
            Cell::Empty => None,
        }
    }

    #[test]
    fn initial_stack_shows_configured_layers() {
        let p = profile();
        let s = LayerStack::new(&p);
        assert_eq!(s.order(), ["Dev", "Gfx", "Main", "Menu"]);
        assert_eq!(text(&s, &p, "2,1").as_deref(), Some("Main@2,1"));
        assert_eq!(text(&s, &p, "2,3").as_deref(), Some("Main:blank"));
        assert_eq!(text(&s, &p, "4,2").as_deref(), Some("Menu@4,2"));
    }

    #[test]
    fn fill_hides_lower_buttons_and_groups_are_exclusive() {
        let p = profile();
        let mut s = LayerStack::new(&p);
        s.apply(&p, LayerOp::Show, "Dev");
        // Dev's fill hides Main's button at 2,1; its own button shows at 2,3.
        assert_eq!(text(&s, &p, "2,1").as_deref(), Some("Dev:blank"));
        assert_eq!(text(&s, &p, "2,3").as_deref(), Some("Dev@2,3"));
        // Rows Dev does not cover still show Main.
        assert_eq!(text(&s, &p, "1,1").as_deref(), Some("Main@1,1"));

        s.apply(&p, LayerOp::Show, "Gfx");
        assert!(!s.is_visible("Dev"), "same group: Dev is hidden");
        assert_eq!(text(&s, &p, "2,4").as_deref(), Some("Gfx@2,4"));
        assert_eq!(text(&s, &p, "2,3").as_deref(), Some("Gfx:blank"));
    }

    #[test]
    fn unstack_to_hides_everything_above() {
        let p = profile();
        let mut s = LayerStack::new(&p);
        s.apply(&p, LayerOp::Show, "Dev");
        s.unstack_to("Menu", false);
        assert!(!s.is_visible("Dev"));
        assert!(s.is_visible("Menu") && s.is_visible("Main"));
        assert_eq!(text(&s, &p, "2,1").as_deref(), Some("Main@2,1"));
        s.unstack_to("Main", true);
        assert_eq!(text(&s, &p, "1,1"), None);
    }

    #[test]
    fn toggle_and_active_style() {
        let mut p = profile();
        let menu_dev = p
            .layers
            .get_mut("Menu")
            .unwrap()
            .buttons
            .get_mut(&"4,2".parse().unwrap())
            .unwrap();
        menu_dev.appearance.icon_scale = Some(0.5);
        menu_dev.action = Some(Action::Layer {
            op: LayerOp::Toggle,
            layer: "Dev".into(),
        });
        menu_dev.active = Some(crate::ActiveStyle {
            when: "Dev".into(),
            style: Appearance {
                icon_scale: Some(0.8),
                ..Default::default()
            },
        });
        let pos: Pos = "4,2".parse().unwrap();
        let mut s = LayerStack::new(&p);
        assert_eq!(s.appearance(&p, pos).unwrap().icon_scale, Some(0.5));
        s.apply(&p, LayerOp::Toggle, "Dev");
        assert_eq!(s.appearance(&p, pos).unwrap().icon_scale, Some(0.8));
        s.apply(&p, LayerOp::Toggle, "Dev");
        assert!(!s.is_visible("Dev"));
    }

    #[test]
    fn groups_apply_to_the_initial_stack_and_on_reload() {
        let mut p = profile();
        p.settings.stack = vec!["Main".into(), "Dev".into(), "Gfx".into(), "Menu".into()];
        let s = LayerStack::new(&p);
        assert!(
            s.is_visible("Gfx") && !s.is_visible("Dev"),
            "{:?}",
            s.visible()
        );
        assert_eq!(s.visible(), ["Main", "Gfx", "Menu"]);

        // Two visible layers gathered into a group on reload: the higher stays.
        let mut p = profile();
        p.settings.groups.clear();
        let mut s = LayerStack::new(&p);
        s.apply(&p, LayerOp::Show, "Dev");
        s.apply(&p, LayerOp::Show, "Gfx");
        assert!(s.is_visible("Dev") && s.is_visible("Gfx"));
        p.settings
            .groups
            .insert("menu".into(), vec!["Dev".into(), "Gfx".into()]);
        s.sync_with(&p);
        assert!(s.is_visible("Gfx") && !s.is_visible("Dev"));
        assert!(s.is_visible("Main") && s.is_visible("Menu"));
    }

    #[test]
    fn sync_keeps_state_across_reload() {
        let mut p = profile();
        let mut s = LayerStack::new(&p);
        s.apply(&p, LayerOp::Show, "Dev");
        p.layers.remove("Gfx");
        p.layers.insert("New".into(), layer("New", &[], &[]));
        s.sync_with(&p);
        assert_eq!(s.order(), ["New", "Main", "Menu", "Dev"]);
        assert!(s.is_visible("Dev") && !s.is_visible("New"));
    }
}
