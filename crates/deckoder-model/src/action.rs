//! What a key does when pressed.

use serde::{Deserialize, Serialize};

use std::collections::BTreeMap;

use crate::{AudioDevice, ContextValue, VolumeChange};

/// A built-in action. Written in TOML as an inline table with a `type` field:
///
/// ```toml
/// action = { type = "launch", program = "firefox", mode = "single" }
/// action = { type = "open", target = "https://example.org" }
/// action = { type = "layer", op = "show", layer = "Dev" }
/// action = { type = "unstack_to", layer = "Menu" }
/// action = { type = "keys", keys = "ctrl+shift+t" }
/// action = { type = "type", text = "Bonjour" }
/// action = { type = "volume", change = "+5%" }
/// action = { type = "app", app = "freecad", command = "Sketcher_CreateLine" }
/// action = { type = "sequence", actions = [
///     { type = "launch", program = "kate" },
///     { type = "wait", seconds = 1.5 },
///     { type = "type", text = "Bonjour" },
/// ] }
/// ```
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Start a program.
    Launch {
        program: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "LaunchMode::is_default")]
        mode: LaunchMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_dir: Option<String>,
    },
    /// Open a URL or a file with the desktop's default application. A web page
    /// (`http://`, `https://`) goes to `browser`, or else to the deck's
    /// [`browser`](crate::DeckSettings::browser), when one is set.
    Open {
        target: String,
        /// Program and arguments to open a web page with, the URL added last:
        /// `["firefox", "-P", "vpn"]`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        browser: Vec<String>,
    },
    /// Change the visibility of a layer.
    Layer { op: LayerOp, layer: String },
    /// Hide every layer above `layer` (and `layer` itself if `included`).
    UnstackTo {
        layer: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        included: bool,
    },
    /// Press key combinations, separated by spaces: `"ctrl+shift+t"`,
    /// `"ctrl+k ctrl+c"`. Keys are named as in the keyboard layout (`a`, `F5`,
    /// `Return`, `XF86AudioPlay`…).
    Keys { keys: String },
    /// Type a text, character by character, with the current keyboard layout.
    /// `{Suppr}`, `{ctrl+a}`… press keys on the way (see [`typed_parts`]);
    /// `{{` and `}}` type the braces themselves.
    Type { text: String },
    /// Change the volume or mute state of the default output or input.
    Volume {
        #[serde(default, skip_serializing_if = "AudioDevice::is_output")]
        device: AudioDevice,
        change: VolumeChange,
    },
    /// Run several actions in order.
    Sequence { actions: Vec<Action> },
    /// In a sequence, wait before the next action; the deck stays responsive.
    /// Does nothing on its own.
    Wait { seconds: f64 },
    /// Run a command of an application connected to Deckoder through its plugin
    /// (FreeCAD…): the instance whose window has the focus, else the last one
    /// that connected. Nothing happens if the application is not connected.
    App {
        app: String,
        command: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        args: BTreeMap<String, ContextValue>,
    },
}

/// A piece of an [`Action::Type`] text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Typed {
    Text(String),
    /// Key combinations, as in [`Action::Keys`].
    Keys(String),
}

/// Splits a text to type into texts and keys: `"abc{Suppr}{ctrl+a}d"`.
///
/// Braces hold keys only when they look like key names (letters, digits, `+`,
/// `_`, spaces), so `{ return 1; }` or `{}` are typed as they are; `{{` and `}}`
/// always type one brace.
pub fn typed_parts(text: &str) -> Vec<Typed> {
    fn is_keys(s: &str) -> bool {
        !s.trim().is_empty()
            && s.chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '+' | '_' | ' '))
    }
    let mut parts = Vec::new();
    let mut plain = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if let Some(r) = rest.strip_prefix("{{").or_else(|| rest.strip_prefix("}}")) {
            plain.push(c);
            rest = r;
            continue;
        }
        if c == '{'
            && let Some(end) = rest.find('}')
            && is_keys(&rest[1..end])
        {
            if !plain.is_empty() {
                parts.push(Typed::Text(std::mem::take(&mut plain)));
            }
            parts.push(Typed::Keys(rest[1..end].trim().to_owned()));
            rest = &rest[end + 1..];
            continue;
        }
        plain.push(c);
        rest = &rest[c.len_utf8()..];
    }
    if !plain.is_empty() {
        parts.push(Typed::Text(plain));
    }
    parts
}

/// Whether `target` is a web page, which a configured browser opens.
pub fn is_web_url(target: &str) -> bool {
    let t = target.trim_start().to_ascii_lowercase();
    t.starts_with("http://") || t.starts_with("https://")
}

/// Longest [`Action::Wait`]: a longer one is shortened to this.
pub const MAX_WAIT_SECONDS: f64 = 600.0;

impl Action {
    /// Names of the layers this action refers to, for validation.
    /// The `wait` durations that are not a finite, non-negative number of
    /// seconds (TOML accepts `nan` and `inf`).
    pub fn invalid_waits(&self) -> Vec<f64> {
        match self {
            Action::Wait { seconds } if !seconds.is_finite() || *seconds < 0.0 => vec![*seconds],
            Action::Sequence { actions } => {
                actions.iter().flat_map(Action::invalid_waits).collect()
            }
            _ => vec![],
        }
    }

    pub fn layer_refs(&self) -> Vec<&str> {
        match self {
            Action::Layer { layer, .. } | Action::UnstackTo { layer, .. } => vec![layer.as_str()],
            Action::Sequence { actions } => actions.iter().flat_map(Action::layer_refs).collect(),
            Action::Launch { .. }
            | Action::Open { .. }
            | Action::Keys { .. }
            | Action::Type { .. }
            | Action::Volume { .. }
            | Action::Wait { .. }
            | Action::App { .. } => vec![],
        }
    }
}

impl LaunchMode {
    fn is_default(&self) -> bool {
        *self == LaunchMode::default()
    }
}

/// What to do when the program is already running.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchMode {
    /// Always start a new instance.
    #[default]
    Multiple,
    /// Start it only if it is not running; otherwise bring it to the front.
    Single,
    /// Like `single`, but minimise it when it is already in front.
    Toggle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerOp {
    /// Bring the layer to the top of the stack and make it visible. The other
    /// layers of its exclusive groups are hidden.
    Show,
    Hide,
    /// Hide it if visible, show it otherwise.
    Toggle,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TOML reads `nan` and `inf`: such waits are reported, even nested.
    #[test]
    fn invalid_waits_are_found() {
        let a: Action = toml::from_str(
            r#"type = "sequence"
            actions = [
                { type = "wait", seconds = 1.5 },
                { type = "sequence", actions = [{ type = "wait", seconds = nan }] },
                { type = "wait", seconds = -inf },
            ]"#,
        )
        .unwrap();
        let bad = a.invalid_waits();
        assert_eq!(bad.len(), 2);
        assert!(bad[0].is_nan() && bad[1] == f64::NEG_INFINITY);
    }

    #[test]
    fn typed_text_holds_keys_in_braces() {
        use Typed::*;
        let t = |s: &str| Text(s.into());
        let k = |s: &str| Keys(s.into());
        assert_eq!(typed_parts("abc"), [t("abc")]);
        assert_eq!(
            typed_parts("{ctrl+a}{Suppr}bonjour{Entrée}"),
            [k("ctrl+a"), k("Suppr"), t("bonjour"), k("Entrée")]
        );
        assert_eq!(typed_parts("a{ Tab }b"), [t("a"), k("Tab"), t("b")]);
        // Doubled braces, and braces that are not keys, are typed.
        assert_eq!(typed_parts("{{Suppr}}"), [t("{Suppr}")]);
        assert_eq!(typed_parts("fn f() {}"), [t("fn f() {}")]);
        assert_eq!(
            typed_parts("if (x) { return 1; }"),
            [t("if (x) { return 1; }")]
        );
        assert_eq!(typed_parts("{a"), [t("{a")]);
        assert_eq!(typed_parts("é}"), [t("é}")]);
        assert!(typed_parts("").is_empty());
    }

    #[derive(Deserialize)]
    struct W {
        action: Action,
    }

    fn parse(s: &str) -> Result<Action, toml::de::Error> {
        toml::from_str::<W>(s).map(|w| w.action)
    }

    #[test]
    fn parses_each_kind() {
        assert_eq!(
            parse(r#"action = { type = "launch", program = "kate", mode = "single" }"#).unwrap(),
            Action::Launch {
                program: "kate".into(),
                args: vec![],
                mode: LaunchMode::Single,
                working_dir: None
            }
        );
        assert_eq!(
            parse(r#"action = { type = "layer", op = "toggle", layer = "Dev" }"#).unwrap(),
            Action::Layer {
                op: LayerOp::Toggle,
                layer: "Dev".into()
            }
        );
        let seq = parse(
            r#"action = { type = "sequence", actions = [
                { type = "unstack_to", layer = "Menu" },
                { type = "open", target = "https://example.org" },
            ] }"#,
        )
        .unwrap();
        assert_eq!(seq.layer_refs(), vec!["Menu"]);
    }

    #[test]
    fn parses_desktop_actions() {
        assert_eq!(
            parse(r#"action = { type = "keys", keys = "ctrl+shift+t" }"#).unwrap(),
            Action::Keys {
                keys: "ctrl+shift+t".into()
            }
        );
        assert_eq!(
            parse(r#"action = { type = "volume", device = "input", change = "toggle_mute" }"#)
                .unwrap(),
            Action::Volume {
                device: AudioDevice::Input,
                change: VolumeChange::ToggleMute
            }
        );
        assert!(parse(r#"action = { type = "volume", change = "fort" }"#).is_err());
        let a = Action::Volume {
            device: AudioDevice::Output,
            change: VolumeChange::Up(5),
        };
        #[derive(Serialize)]
        struct S<'a> {
            action: &'a Action,
        }
        assert_eq!(
            toml::to_string(&S { action: &a }).unwrap().trim(),
            r#"[action]
type = "volume"
change = "+5%""#
        );
    }

    #[test]
    fn parses_application_commands() {
        let a = parse(r#"action = { type = "app", app = "freecad", command = "Std_ViewFitAll" }"#)
            .unwrap();
        assert_eq!(
            a,
            Action::App {
                app: "freecad".into(),
                command: "Std_ViewFitAll".into(),
                args: BTreeMap::new(),
            }
        );
        let with_args = parse(
            r#"action = { type = "app", app = "blender", command = "mesh.subdivide", args = { number_cuts = 2 } }"#,
        )
        .unwrap();
        let Action::App { args, .. } = with_args else {
            unreachable!()
        };
        assert_eq!(args["number_cuts"], ContextValue::Int(2));
    }

    #[test]
    fn rejects_typos() {
        assert!(parse(r#"action = { type = "launch", programme = "kate" }"#).is_err());
        assert!(parse(r#"action = { type = "lanch", program = "kate" }"#).is_err());
    }
}
