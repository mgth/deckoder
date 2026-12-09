//! Keystrokes through a virtual keyboard (uinput), translated with the desktop's
//! keyboard layout: `ctrl+z` presses the key that types `z`, wherever the layout
//! puts it, and a text is typed character by character.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use deckoder_model::KeyboardSettings;
use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, EventType, InputEvent, KeyCode};
use xkbcommon::xkb;

/// Linux key codes of the modifiers pressed for a combination.
const LEFTCTRL: u16 = 29;
const LEFTSHIFT: u16 = 42;
const LEFTALT: u16 = 56;
const LEFTMETA: u16 = 125;
const RIGHTALT: u16 = 100;
/// Highest key code the virtual keyboard declares (`KEY_MICMUTE`).
const LAST_KEY: u16 = 248;
/// Pause between events: compositors drop events sent too close together.
const EVENT_GAP: Duration = Duration::from_millis(4);
/// Time for the compositor to adopt a new input device.
const DEVICE_SETTLE: Duration = Duration::from_millis(300);

/// Keyboard layout names, as in XKB (RMLVO).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    pub layout: String,
    pub variant: String,
    pub model: String,
    pub options: String,
}

impl Layout {
    /// The profile's layout if set, else KDE's, else the system's, else `us`.
    pub fn detect(settings: &KeyboardSettings) -> Layout {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| home.map(|h| h.join(".config")));
        let mut l = config
            .and_then(|c| std::fs::read_to_string(c.join("kxkbrc")).ok())
            .and_then(|t| from_kxkbrc(&t))
            .or_else(|| {
                std::fs::read_to_string(Path::new("/etc/X11/xorg.conf.d/00-keyboard.conf"))
                    .ok()
                    .and_then(|t| from_xorg_conf(&t))
            })
            .unwrap_or_else(|| Layout {
                layout: "us".into(),
                ..Default::default()
            });
        if !settings.layout.is_empty() {
            l.layout = settings.layout.clone();
            l.variant = settings.variant.clone();
        }
        l
    }
}

/// First layout of KDE's keyboard settings, when they are in use.
fn from_kxkbrc(text: &str) -> Option<Layout> {
    let mut in_layout = false;
    let mut v: HashMap<&str, &str> = HashMap::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_layout = line == "[Layout]";
        } else if in_layout && let Some((k, val)) = line.split_once('=') {
            v.insert(k.trim(), val.trim());
        }
    }
    if v.get("Use") != Some(&"true") {
        return None;
    }
    let first = |k: &str| {
        v.get(k)
            .and_then(|s| s.split(',').next())
            .unwrap_or("")
            .to_owned()
    };
    let layout = first("LayoutList");
    (!layout.is_empty()).then(|| Layout {
        layout,
        variant: first("VariantList"),
        model: v.get("Model").copied().unwrap_or("").to_owned(),
        options: v.get("Options").copied().unwrap_or("").to_owned(),
    })
}

/// Layout set by `localectl` in the X11 configuration.
fn from_xorg_conf(text: &str) -> Option<Layout> {
    let get = |key: &str| {
        text.lines()
            .map(str::trim)
            .filter(|l| l.starts_with("Option"))
            .find_map(|l| {
                let mut parts = l.split('"').skip(1).step_by(2);
                (parts.next()? == key).then(|| parts.next().unwrap_or("").to_owned())
            })
            .unwrap_or_default()
    };
    let layout = get("XkbLayout");
    (!layout.is_empty()).then(|| Layout {
        layout: layout.split(',').next().unwrap_or("").to_owned(),
        variant: get("XkbVariant").split(',').next().unwrap_or("").to_owned(),
        model: get("XkbModel"),
        options: get("XkbOptions"),
    })
}

/// One key press, with the modifiers held around it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stroke {
    pub mods: Vec<u16>,
    pub key: u16,
}

/// Which key, with which modifiers, gives each keysym in a layout.
pub struct Keymap {
    by_sym: HashMap<u32, Stroke>,
    layout: Layout,
}

impl Keymap {
    pub fn new(layout: &Layout) -> Result<Keymap, String> {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let options = (!layout.options.is_empty()).then(|| layout.options.clone());
        let keymap = xkb::Keymap::new_from_names(
            &ctx,
            "evdev",
            &layout.model,
            &layout.layout,
            &layout.variant,
            options,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| {
            format!(
                "disposition clavier « {} {} » inconnue",
                layout.layout, layout.variant
            )
        })?;
        let mod_keys: Vec<(u32, u16)> = [
            (xkb::MOD_NAME_SHIFT, LEFTSHIFT),
            (xkb::MOD_NAME_CTRL, LEFTCTRL),
            (xkb::MOD_NAME_ALT, LEFTALT),
            (xkb::MOD_NAME_LOGO, LEFTMETA),
            ("Mod5", RIGHTALT),
        ]
        .into_iter()
        .filter_map(|(name, key)| {
            let i = keymap.mod_get_index(name);
            (i != xkb::MOD_INVALID).then_some((1u32 << i, key))
        })
        .collect();
        let known: u32 = mod_keys.iter().map(|(m, _)| m).fold(0, |a, b| a | b);

        // (level, keycode) of the best key found so far for each keysym.
        let mut best: HashMap<u32, (u32, u32, Stroke)> = HashMap::new();
        let (min, max) = (keymap.min_keycode().raw(), keymap.max_keycode().raw());
        for kc in min..=max {
            let code = xkb::Keycode::new(kc);
            if keymap.num_layouts_for_key(code) == 0 || kc < 8 || kc - 8 > LAST_KEY as u32 {
                continue;
            }
            for level in 0..keymap.num_levels_for_key(code, 0) {
                let mut masks = [0u32; 8];
                let n = keymap.key_get_mods_for_level(code, 0, level, &mut masks);
                // The simplest modifier set that only uses keys we can press.
                let Some(mask) = masks[..n]
                    .iter()
                    .copied()
                    .filter(|m| m & !known == 0)
                    .min_by_key(|m| m.count_ones())
                else {
                    continue;
                };
                let mods: Vec<u16> = mod_keys
                    .iter()
                    .filter(|(m, _)| mask & m != 0)
                    .map(|(_, k)| *k)
                    .collect();
                for sym in keymap.key_get_syms_by_level(code, 0, level) {
                    let raw = sym.raw();
                    let better = best
                        .get(&raw)
                        .is_none_or(|(l, k, _)| (level, kc) < (*l, *k));
                    if better {
                        let stroke = Stroke {
                            mods: mods.clone(),
                            key: (kc - 8) as u16,
                        };
                        best.insert(raw, (level, kc, stroke));
                    }
                }
            }
        }
        Ok(Keymap {
            by_sym: best.into_iter().map(|(s, (_, _, st))| (s, st)).collect(),
            layout: layout.clone(),
        })
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// Strokes of space-separated combinations: `"ctrl+shift+t"`, `"ctrl+k ctrl+c"`.
    pub fn combos(&self, spec: &str) -> Result<Vec<Stroke>, String> {
        let strokes: Vec<Stroke> = spec
            .split_whitespace()
            .map(|c| self.combo(c))
            .collect::<Result<_, _>>()?;
        if strokes.is_empty() {
            return Err("aucune touche".into());
        }
        Ok(strokes)
    }

    fn combo(&self, combo: &str) -> Result<Stroke, String> {
        // `ctrl++` ends with the `+` key itself.
        let (mods_part, key_name) = match combo.strip_suffix("++") {
            Some(m) => (m, "plus"),
            None => match combo.rsplit_once('+') {
                Some((m, k)) => (m, k),
                None => ("", combo),
            },
        };
        let mut mods = Vec::new();
        for m in mods_part.split('+').filter(|m| !m.is_empty()) {
            let key = match m.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => LEFTCTRL,
                "shift" => LEFTSHIFT,
                "alt" => LEFTALT,
                "altgr" => RIGHTALT,
                "super" | "meta" | "win" | "logo" => LEFTMETA,
                other => return Err(format!("modificateur inconnu « {other} » dans « {combo} »")),
            };
            if !mods.contains(&key) {
                mods.push(key);
            }
        }
        let sym = keysym(key_name).ok_or_else(|| format!("touche inconnue « {key_name} »"))?;
        let stroke = self.by_sym.get(&sym).ok_or_else(|| {
            format!(
                "« {key_name} » n'est pas sur le clavier {}",
                self.layout.layout
            )
        })?;
        for m in &stroke.mods {
            if !mods.contains(m) {
                mods.push(*m);
            }
        }
        Ok(Stroke {
            mods,
            key: stroke.key,
        })
    }

    /// Strokes that type `text`.
    pub fn text(&self, text: &str) -> Result<Vec<Stroke>, String> {
        text.chars()
            .map(|c| {
                let sym = match c {
                    '\n' => xkb::keysyms::KEY_Return,
                    '\t' => xkb::keysyms::KEY_Tab,
                    c => xkb::utf32_to_keysym(c as u32).raw(),
                };
                self.by_sym.get(&sym).cloned().ok_or_else(|| {
                    format!(
                        "le caractère « {c} » ne se tape pas directement sur le clavier {}",
                        self.layout.layout
                    )
                })
            })
            .collect()
    }
}

/// Keysym of a key name: XKB names (`Return`, `F5`, `XF86AudioPlay`, `eacute`),
/// a few usual aliases, or the character itself.
fn keysym(name: &str) -> Option<u32> {
    let alias = match name.to_lowercase().as_str() {
        "enter" | "entrée" | "entree" => "Return",
        "esc" | "échap" | "echap" => "Escape",
        "del" | "suppr" => "Delete",
        "ins" | "inser" => "Insert",
        "backspace" | "effacer" => "BackSpace",
        "début" | "debut" => "Home",
        "fin" => "End",
        "gauche" => "Left",
        "droite" => "Right",
        "haut" => "Up",
        "bas" => "Down",
        "espace" => "space",
        "pageup" | "pgup" => "Prior",
        "pagedown" | "pgdn" => "Next",
        "capslock" => "Caps_Lock",
        "printscreen" | "print" => "Print",
        _ => name,
    };
    let raw = xkb::keysym_from_name(alias, xkb::KEYSYM_NO_FLAGS).raw();
    if raw != xkb::keysyms::KEY_NoSymbol {
        return Some(raw);
    }
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return Some(xkb::utf32_to_keysym(c as u32).raw());
    }
    let raw = xkb::keysym_from_name(alias, xkb::KEYSYM_CASE_INSENSITIVE).raw();
    (raw != xkb::keysyms::KEY_NoSymbol).then_some(raw)
}

/// The virtual keyboard.
pub struct Keyboard {
    device: VirtualDevice,
    keymap: Keymap,
    fresh: bool,
}

impl Keyboard {
    pub fn new(layout: &Layout) -> Result<Keyboard, String> {
        let keymap = Keymap::new(layout)?;
        let mut keys = AttributeSet::<KeyCode>::new();
        for code in 1..=LAST_KEY {
            keys.insert(KeyCode(code));
        }
        let device = VirtualDevice::builder()
            .and_then(|b| b.name("Deckoder").with_keys(&keys))
            .and_then(|b| b.build())
            .map_err(|e| {
                format!("clavier virtuel impossible (/dev/uinput, groupe input ?) : {e}")
            })?;
        Ok(Keyboard {
            device,
            keymap,
            fresh: true,
        })
    }

    pub fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    pub fn send(&mut self, strokes: &[Stroke]) -> Result<(), String> {
        if self.fresh {
            std::thread::sleep(DEVICE_SETTLE);
            self.fresh = false;
        }
        for s in strokes {
            for m in &s.mods {
                self.emit(*m, 1)?;
            }
            self.emit(s.key, 1)?;
            self.emit(s.key, 0)?;
            for m in s.mods.iter().rev() {
                self.emit(*m, 0)?;
            }
        }
        Ok(())
    }

    fn emit(&mut self, code: u16, value: i32) -> Result<(), String> {
        self.device
            .emit(&[InputEvent::new(EventType::KEY.0, code, value)])
            .map_err(|e| format!("frappe impossible : {e}"))?;
        std::thread::sleep(EVENT_GAP);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(l: &str) -> Layout {
        Layout {
            layout: l.into(),
            ..Default::default()
        }
    }

    // Linux key codes, by position on the keyboard.
    const KEY_Q: u16 = 16;
    const KEY_W: u16 = 17;
    const KEY_T: u16 = 20;
    const KEY_A: u16 = 30;
    const KEY_2: u16 = 3;
    const KEY_ENTER: u16 = 28;

    #[test]
    fn combos_follow_the_layout() {
        let fr = Keymap::new(&layout("fr")).unwrap();
        // On AZERTY, "z" is where QWERTY has "w", "a" where it has "q".
        assert_eq!(
            fr.combos("ctrl+z").unwrap(),
            [Stroke {
                mods: vec![LEFTCTRL],
                key: KEY_W
            }]
        );
        assert_eq!(fr.combos("ctrl+a").unwrap()[0].key, KEY_Q);
        let us = Keymap::new(&layout("us")).unwrap();
        assert_eq!(us.combos("ctrl+a").unwrap()[0].key, KEY_A);
        assert_eq!(
            us.combos("ctrl+shift+t ctrl+Return").unwrap(),
            [
                Stroke {
                    mods: vec![LEFTCTRL, LEFTSHIFT],
                    key: KEY_T
                },
                Stroke {
                    mods: vec![LEFTCTRL],
                    key: KEY_ENTER
                }
            ]
        );
        assert_eq!(us.combos("enter").unwrap()[0].key, KEY_ENTER);
        // French names, whatever their case.
        for (name, key) in [
            ("Suppr", 111),
            ("Entrée", KEY_ENTER),
            ("ÉCHAP", 1),
            ("effacer", 14),
            ("Début", 102),
            ("fin", 107),
            ("gauche", 105),
            ("haut", 103),
            ("espace", 57),
            ("ctrl+Suppr", 111),
        ] {
            assert_eq!(us.combos(name).unwrap()[0].key, key, "{name}");
        }
        assert!(us.combos("hyper+a").is_err());
        assert!(us.combos("ctrl+nosuchkey").is_err());
        assert!(us.combos("  ").is_err());
    }

    #[test]
    fn text_uses_shift_and_altgr() {
        let fr = Keymap::new(&layout("fr")).unwrap();
        // é is a key of its own on AZERTY; 2 needs Shift; @ needs AltGr.
        assert_eq!(
            fr.text("é").unwrap()[0],
            Stroke {
                mods: vec![],
                key: KEY_2
            }
        );
        assert_eq!(
            fr.text("2").unwrap()[0],
            Stroke {
                mods: vec![LEFTSHIFT],
                key: KEY_2
            }
        );
        let at = &fr.text("@").unwrap()[0];
        assert_eq!(at.mods, vec![RIGHTALT]);
        assert_eq!(fr.text("a\n").unwrap()[1].key, KEY_ENTER);
        assert!(fr.text("ê").is_err(), "needs a dead key");
    }

    #[test]
    fn reads_layout_settings() {
        let kx = "[Layout]\nLayoutList=fr,us\nVariantList=oss,\nModel=pc105\nUse=true\n";
        let l = from_kxkbrc(kx).unwrap();
        assert_eq!((l.layout.as_str(), l.variant.as_str()), ("fr", "oss"));
        assert!(from_kxkbrc("[Layout]\nLayoutList=fr\nUse=false\n").is_none());
        let xorg = "Section \"InputClass\"\n  Option \"XkbLayout\" \"fr\"\n  Option \"XkbModel\" \"pc105\"\nEndSection\n";
        let l = from_xorg_conf(xorg).unwrap();
        assert_eq!((l.layout.as_str(), l.model.as_str()), ("fr", "pc105"));
    }
}

#[cfg(test)]
mod live {
    /// Needs /dev/uinput: `cargo test -p deckoder-platform -- --ignored`.
    /// Creates the virtual keyboard and drops it without pressing anything.
    #[test]
    #[ignore]
    fn creates_the_virtual_keyboard() {
        let layout = super::Layout::detect(&Default::default());
        let kb = super::Keyboard::new(&layout).expect("uinput");
        assert!(kb.keymap().combos("ctrl+z").is_ok());
        println!("disposition détectée : {layout:?}");
    }
}
