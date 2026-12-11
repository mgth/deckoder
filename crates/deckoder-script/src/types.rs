//! Button types: a script that declares a `button` table becomes a kind of
//! button the editor offers, with a form for its parameters.
//!
//! ```lua
//! return {
//!     button = {
//!         label = "Site web",
//!         description = "Ouvre une adresse",
//!         params = {
//!             { name = "url", kind = "text", label = "Adresse" },
//!             { name = "titre", kind = "text?" },          -- ? : facultatif
//!             { name = "taille", kind = "number", default = 0.2 },
//!         },
//!     },
//!     press = function(key) deck.open(key.params.url) end,
//! }
//! ```

use std::collections::BTreeMap;

use mlua::{LuaSerdeExt, Table, Value};

/// What a parameter holds; the editor picks its widget from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamKind {
    Text,
    Number,
    Bool,
    /// An icon file or theme icon name.
    Icon,
    /// The name of a layer.
    Layer,
    /// `"#rrggbb"`.
    Color,
    /// Key combinations, as for the `keys` action.
    Keys,
    /// A program to launch.
    Program,
    /// The name of a secret in the desktop's keyring; the script sees its value.
    Secret,
}

impl ParamKind {
    pub const ALL: [ParamKind; 9] = [
        ParamKind::Text,
        ParamKind::Number,
        ParamKind::Bool,
        ParamKind::Icon,
        ParamKind::Layer,
        ParamKind::Color,
        ParamKind::Keys,
        ParamKind::Program,
        ParamKind::Secret,
    ];

    pub fn name(self) -> &'static str {
        match self {
            ParamKind::Text => "text",
            ParamKind::Number => "number",
            ParamKind::Bool => "bool",
            ParamKind::Icon => "icon",
            ParamKind::Layer => "layer",
            ParamKind::Color => "color",
            ParamKind::Keys => "keys",
            ParamKind::Program => "program",
            ParamKind::Secret => "secret",
        }
    }

    fn parse(s: &str) -> Option<ParamKind> {
        ParamKind::ALL.into_iter().find(|k| k.name() == s)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParamSpec {
    pub name: String,
    pub kind: ParamKind,
    /// Shown in the editor; the name if empty.
    pub label: String,
    /// Tooltip.
    pub help: String,
    /// Used when the button does not set the parameter.
    pub default: Option<toml::Value>,
    /// A button may leave it unset, without a default.
    pub optional: bool,
}

impl ParamSpec {
    pub fn label(&self) -> &str {
        if self.label.is_empty() {
            &self.name
        } else {
            &self.label
        }
    }

    /// Must be set by the button.
    pub fn required(&self) -> bool {
        !self.optional && self.default.is_none()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ButtonType {
    pub label: String,
    pub description: String,
    pub params: Vec<ParamSpec>,
}

impl ButtonType {
    /// The parameters a button gets: its own, plus the defaults it leaves out.
    /// Also returns the required parameters it misses.
    pub fn complete(
        &self,
        params: &BTreeMap<String, toml::Value>,
    ) -> (BTreeMap<String, toml::Value>, Vec<String>) {
        let mut out = params.clone();
        let mut missing = Vec::new();
        for p in &self.params {
            if out.contains_key(&p.name) {
                continue;
            }
            match &p.default {
                Some(d) => {
                    out.insert(p.name.clone(), d.clone());
                }
                None if !p.optional => missing.push(p.name.clone()),
                None => {}
            }
        }
        (out, missing)
    }
}

/// Reads the `button` table of a script's module, if it has one.
pub(crate) fn read(lua: &mlua::Lua, module: &Table) -> Result<Option<ButtonType>, String> {
    let t = match module.raw_get::<Value>("button") {
        Ok(Value::Nil) => return Ok(None),
        Ok(Value::Table(t)) => t,
        Ok(other) => {
            return Err(format!(
                "« button » doit être une table (c'est {})",
                other.type_name()
            ));
        }
        Err(e) => return Err(e.to_string()),
    };
    let text = |t: &Table, field: &str| -> Result<String, String> {
        match t.raw_get::<Value>(field) {
            Ok(Value::Nil) => Ok(String::new()),
            Ok(Value::String(s)) => Ok(s.to_string_lossy()),
            _ => Err(format!("button.{field} doit être un texte")),
        }
    };
    let label = text(&t, "label")?;
    let description = text(&t, "description")?;
    let mut params = Vec::new();
    match t.raw_get::<Value>("params") {
        Ok(Value::Nil) => {}
        Ok(Value::Table(list)) => {
            for (i, entry) in list.sequence_values::<Value>().enumerate() {
                let where_ = format!("button.params[{}]", i + 1);
                let Ok(Value::Table(p)) = entry else {
                    return Err(format!(
                        "{where_} doit être une table {{ name = …, kind = … }}"
                    ));
                };
                let name = text(&p, "name").map_err(|e| format!("{where_} : {e}"))?;
                if name.is_empty() {
                    return Err(format!("{where_} : il manque « name »"));
                }
                let kind_text = text(&p, "kind").map_err(|e| format!("{where_} : {e}"))?;
                let (kind_name, optional) = match kind_text.strip_suffix('?') {
                    Some(k) => (k, true),
                    None => (kind_text.as_str(), false),
                };
                let kind = if kind_name.is_empty() {
                    ParamKind::Text
                } else {
                    ParamKind::parse(kind_name).ok_or_else(|| {
                        format!(
                            "{where_} : kind « {kind_name} » inconnu ({})",
                            ParamKind::ALL.map(|k| k.name()).join(", ")
                        )
                    })?
                };
                let optional =
                    optional || matches!(p.raw_get::<Value>("optional"), Ok(Value::Boolean(true)));
                let default = match p.raw_get::<Value>("default") {
                    Ok(Value::Nil) | Err(_) => None,
                    Ok(v) => Some(
                        lua.from_value::<toml::Value>(v)
                            .map_err(|e| format!("{where_} : default : {e}"))?,
                    ),
                };
                params.push(ParamSpec {
                    label: text(&p, "label").map_err(|e| format!("{where_} : {e}"))?,
                    help: text(&p, "help").map_err(|e| format!("{where_} : {e}"))?,
                    name,
                    kind,
                    default,
                    optional,
                });
            }
        }
        Ok(other) => {
            return Err(format!(
                "button.params doit être une liste (c'est {})",
                other.type_name()
            ));
        }
        Err(e) => return Err(e.to_string()),
    }
    Ok(Some(ButtonType {
        label,
        description,
        params,
    }))
}
