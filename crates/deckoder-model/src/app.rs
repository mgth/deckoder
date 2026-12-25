//! Applications connected to Deckoder (FreeCAD, Blender…) through their plugin:
//! the state they report, the commands they offer, and the conditions layers put
//! on that state.
//!
//! An application tells what it is doing as a context, a table of values:
//!
//! ```toml
//! app = "freecad"                    # added by Deckoder: the application's name
//! workbench = "SketcherWorkbench"
//! edit = "Sketch001"                 # absent when nothing is being edited
//! selection = ["Edge", "Edge"]
//! ```
//!
//! A layer shows while the context of the focused application meets its
//! `context` conditions; see [`context_matches`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// A value of an application's context, of a condition on it, or of the
/// arguments of a command.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ContextValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    List(Vec<ContextValue>),
}

/// Named context values.
pub type AppContext = BTreeMap<String, ContextValue>;

/// Context entry holding the application's name, set by Deckoder.
pub const APP_KEY: &str = "app";

impl ContextValue {
    /// Whether the value counts as present: not `false`, `0`, `""` or `[]`.
    pub fn is_set(&self) -> bool {
        match self {
            ContextValue::Bool(b) => *b,
            ContextValue::Int(n) => *n != 0,
            ContextValue::Float(x) => *x != 0.0,
            ContextValue::Text(s) => !s.is_empty(),
            ContextValue::List(l) => !l.is_empty(),
        }
    }

    /// The same value with whole floats turned into integers, as scripts give
    /// every number as a float.
    pub fn normalized(self) -> ContextValue {
        match self {
            ContextValue::Float(x)
                if x.fract() == 0.0 && x.abs() < i64::MAX as f64 && x.is_finite() =>
            {
                ContextValue::Int(x as i64)
            }
            ContextValue::List(l) => {
                ContextValue::List(l.into_iter().map(ContextValue::normalized).collect())
            }
            v => v,
        }
    }

    /// Short text for people: `"Edge"`, `2`, `[Edge, Edge]`.
    pub fn display(&self) -> String {
        match self {
            ContextValue::Bool(b) => b.to_string(),
            ContextValue::Int(n) => n.to_string(),
            ContextValue::Float(x) => x.to_string(),
            ContextValue::Text(s) => s.clone(),
            ContextValue::List(l) => {
                let items: Vec<String> = l.iter().map(ContextValue::display).collect();
                format!("[{}]", items.join(", "))
            }
        }
    }
}

/// Whether `context` meets every condition of `conditions`:
///
/// - `true` asks for the entry to be present ([`ContextValue::is_set`]), whatever
///   its value; `false` for it to be absent or unset;
/// - a list gives alternatives: any of them will do; an empty one, like
///   `false`, asks for the entry to be absent or unset (an empty selection);
/// - any other value asks for an equal value (numbers compare as numbers), or,
///   when the context holds a list, for a list that contains it.
pub fn context_matches(conditions: &AppContext, context: &AppContext) -> bool {
    conditions
        .iter()
        .all(|(key, want)| value_matches(want, context.get(key)))
}

fn value_matches(want: &ContextValue, have: Option<&ContextValue>) -> bool {
    use ContextValue::*;
    match want {
        // What the context held when the conditions were taken from it.
        List(alternatives) if alternatives.is_empty() => have.is_none_or(|h| !h.is_set()),
        List(alternatives) => alternatives.iter().any(|w| value_matches(w, have)),
        Bool(true) => have.is_some_and(ContextValue::is_set),
        Bool(false) => have.is_none_or(|h| !h.is_set()),
        _ => match have {
            None => false,
            Some(List(items)) => items.iter().any(|h| same_scalar(want, h)),
            Some(h) => same_scalar(want, h),
        },
    }
}

fn same_scalar(a: &ContextValue, b: &ContextValue) -> bool {
    use ContextValue::*;
    match (a, b) {
        (Text(a), Text(b)) => a == b,
        (Int(a), Int(b)) => a == b,
        (Int(a), Float(b)) | (Float(b), Int(a)) => *a as f64 == *b,
        (Float(a), Float(b)) => a == b,
        (Bool(a), Bool(b)) => a == b,
        _ => false,
    }
}

/// A command an application offers, as Deckoder shows it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AppCommand {
    /// Name the application knows it by: `Sketcher_CreateLine`.
    pub id: String,
    /// Name for people: « Ligne ».
    #[serde(default)]
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tooltip: String,
    /// Image file of its icon, in Deckoder's cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Whether it can run now.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// On or off, for the commands that toggle something.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
}

fn yes() -> bool {
    true
}

/// The application that owns the focused window: its name and what it reports.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FocusedApp {
    pub name: String,
    /// Its context, [`APP_KEY`] included.
    pub context: AppContext,
}

impl FocusedApp {
    pub fn new(name: &str, mut context: AppContext) -> Self {
        context.insert(APP_KEY.into(), ContextValue::Text(name.into()));
        FocusedApp {
            name: name.into(),
            context,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(toml_text: &str) -> AppContext {
        toml::from_str(toml_text).unwrap()
    }

    /// Conditions taken from a context (« Reprendre le contexte de… ») are met
    /// by that context; an empty list asks for nothing selected.
    #[test]
    fn a_context_meets_itself() {
        let context = ctx(r#"
            app = "freecad"
            workbench = "SketcherWorkbench"
            selection = []
            objects = ["Edge1", "Face2"]
            dof = 0
            ratio = 0.5
            edit = false
            doc = ""
        "#);
        assert!(context_matches(&context, &context));
        let nothing_selected = ctx("selection = []");
        assert!(context_matches(&nothing_selected, &ctx("")));
        assert!(context_matches(&nothing_selected, &ctx("selection = []")));
        assert!(!context_matches(
            &nothing_selected,
            &ctx(r#"selection = ["Edge1"]"#)
        ));
    }

    #[test]
    fn conditions_match_values_presence_and_alternatives() {
        let c = ctx(r#"
            app = "freecad"
            workbench = "SketcherWorkbench"
            edit = "Sketch001"
            selection = ["Edge", "Edge"]
            count = 2
            solid = false
        "#);
        let m = |cond: &str| context_matches(&ctx(cond), &c);
        assert!(m(""), "no condition");
        assert!(m(r#"workbench = "SketcherWorkbench""#));
        assert!(!m(r#"workbench = "PartDesignWorkbench""#));
        assert!(m(
            r#"workbench = ["PartDesignWorkbench", "SketcherWorkbench"]"#
        ));
        assert!(m("edit = true"));
        assert!(!m("edit = false"));
        assert!(m("absent = false"), "absent counts as unset");
        assert!(!m("absent = true"));
        assert!(m("solid = false"));
        assert!(m(r#"selection = "Edge""#), "a list holding it");
        assert!(!m(r#"selection = "Face""#));
        assert!(m("count = 2.0"), "numbers compare as numbers");
        assert!(!m(r#"count = "2""#), "but not with texts");
        assert!(m(r#"app = "freecad"
                     workbench = "SketcherWorkbench""#));
        assert!(!m(r#"app = "blender"
                      workbench = "SketcherWorkbench""#));
    }

    #[test]
    fn values_read_the_same_from_toml_and_json_like_sources() {
        let v: AppContext = toml::from_str(
            r#"a = 1
b = 1.5
c = "x"
d = [1, "y"]
e = true"#,
        )
        .unwrap();
        assert_eq!(v["a"], ContextValue::Int(1));
        assert_eq!(v["b"], ContextValue::Float(1.5));
        assert_eq!(
            v["d"],
            ContextValue::List(vec![ContextValue::Int(1), ContextValue::Text("y".into())])
        );
        assert_eq!(ContextValue::Float(3.0).normalized(), ContextValue::Int(3));
        assert_eq!(v["d"].display(), "[1, y]");
        let f = FocusedApp::new("freecad", AppContext::new());
        assert_eq!(f.context[APP_KEY], ContextValue::Text("freecad".into()));
    }
}
