//! Profile edits that touch several places at once.

use crate::{Action, Layer, Profile};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EditError {
    #[error("le nom de calque est vide ou contient un caractère interdit (/ \\ . en tête)")]
    BadName,
    #[error("un calque « {0} » existe déjà")]
    Exists(String),
    #[error("le calque « {0} » n'existe pas")]
    Missing(String),
}

/// Whether `name` can be a layer name, which is also a file name.
pub fn valid_layer_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.trim() == name
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0'])
}

impl Profile {
    /// Adds an empty layer, hidden.
    pub fn add_layer(&mut self, name: &str) -> Result<(), EditError> {
        if !valid_layer_name(name) {
            return Err(EditError::BadName);
        }
        if self.layers.contains_key(name) {
            return Err(EditError::Exists(name.into()));
        }
        self.layers.insert(
            name.into(),
            Layer {
                name: name.into(),
                ..Default::default()
            },
        );
        Ok(())
    }

    /// Renames a layer and every reference to it: start-up stack, groups, actions
    /// and active styles.
    pub fn rename_layer(&mut self, old: &str, new: &str) -> Result<(), EditError> {
        if !valid_layer_name(new) {
            return Err(EditError::BadName);
        }
        if self.layers.contains_key(new) {
            return Err(EditError::Exists(new.into()));
        }
        let mut layer = self
            .layers
            .remove(old)
            .ok_or_else(|| EditError::Missing(old.into()))?;
        layer.name = new.into();
        self.layers.insert(new.into(), layer);
        let rename = |s: &mut String| {
            if s == old {
                *s = new.into();
            }
        };
        self.settings.stack.iter_mut().for_each(rename);
        for members in self.settings.groups.values_mut() {
            members.iter_mut().for_each(rename);
        }
        for layer in self.layers.values_mut() {
            for button in layer.buttons.values_mut() {
                if let Some(a) = &mut button.action {
                    rename_in_action(a, old, new);
                }
                if let Some(active) = &mut button.active {
                    rename(&mut active.when);
                }
            }
        }
        Ok(())
    }

    /// Removes a layer and drops it from the start-up stack and the groups. Actions
    /// that refer to it are left alone and show up in [`Profile::warnings`].
    pub fn remove_layer(&mut self, name: &str) -> Option<Layer> {
        let layer = self.layers.remove(name)?;
        self.settings.stack.retain(|n| n != name);
        for members in self.settings.groups.values_mut() {
            members.retain(|n| n != name);
        }
        Some(layer)
    }

    /// Names of the layers in which an action or active style refers to `name`.
    pub fn layers_referring_to(&self, name: &str) -> Vec<String> {
        self.layers
            .values()
            .filter(|l| {
                l.buttons.values().any(|b| {
                    b.action
                        .as_ref()
                        .is_some_and(|a| a.layer_refs().contains(&name))
                        || b.active.as_ref().is_some_and(|a| a.when == name)
                })
            })
            .map(|l| l.name.clone())
            .collect()
    }
}

fn rename_in_action(action: &mut Action, old: &str, new: &str) {
    match action {
        Action::Layer { layer, .. } | Action::UnstackTo { layer, .. } if layer == old => {
            *layer = new.into()
        }
        Action::Sequence { actions } => actions
            .iter_mut()
            .for_each(|a| rename_in_action(a, old, new)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ActiveStyle, Button, DeckSettings, LayerOp, Pos};

    #[test]
    fn set_filled_rewrites_zones() {
        let mut l = Layer::default();
        for col in 0..8 {
            l.set_filled(Pos::new(1, col), true);
        }
        assert_eq!(l.fill, vec!["2,1-2,8".parse().unwrap()]);
        for col in 0..8 {
            l.set_filled(Pos::new(2, col), true);
        }
        assert_eq!(l.fill, vec!["2,1-3,8".parse().unwrap()]);
        l.set_filled(Pos::new(1, 3), false);
        assert!(!l.is_filled(Pos::new(1, 3)));
        assert!(l.is_filled(Pos::new(1, 2)) && l.is_filled(Pos::new(2, 3)));
        assert_eq!(l.fill_cells().len(), 15);
        assert_eq!(l.fill.len(), 3, "{:?}", l.fill);
    }

    #[test]
    fn rename_updates_every_reference() {
        let mut menu = Layer {
            name: "Menu".into(),
            ..Default::default()
        };
        menu.buttons.insert(
            Pos::new(3, 1),
            Button {
                action: Some(Action::Sequence {
                    actions: vec![Action::Layer {
                        op: LayerOp::Show,
                        layer: "Dev".into(),
                    }],
                }),
                active: Some(ActiveStyle {
                    when: "Dev".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let dev = Layer {
            name: "Dev".into(),
            ..Default::default()
        };
        let mut p = Profile {
            dir: ".".into(),
            settings: DeckSettings {
                stack: vec!["Menu".into(), "Dev".into()],
                ..Default::default()
            },
            layers: [menu, dev]
                .into_iter()
                .map(|l| (l.name.clone(), l))
                .collect(),
        };
        p.settings.groups.insert("g".into(), vec!["Dev".into()]);
        assert_eq!(p.layers_referring_to("Dev"), vec!["Menu".to_string()]);
        p.rename_layer("Dev", "Code").unwrap();
        assert!(p.warnings().is_empty(), "{:?}", p.warnings());
        assert_eq!(p.layers["Code"].name, "Code");
        assert_eq!(p.settings.groups["g"], vec!["Code".to_string()]);
        assert_eq!(
            p.rename_layer("Menu", "Code"),
            Err(EditError::Exists("Code".into()))
        );
        assert_eq!(p.rename_layer("Menu", "a/b"), Err(EditError::BadName));
        p.remove_layer("Code");
        assert_eq!(p.settings.stack, vec!["Menu".to_string()]);
        assert!(p.settings.groups["g"].is_empty());
        assert_eq!(p.warnings().len(), 2, "dangling action and active style");
    }
}
