//! Desktop notions shared by the model, the engine and the platform: audio
//! devices, volume changes, windows, sleep inhibitors.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// The default output (speakers, headphones) or input (microphone).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioDevice {
    #[default]
    Output,
    Input,
}

impl AudioDevice {
    pub fn is_output(&self) -> bool {
        *self == AudioDevice::Output
    }
}

/// A volume change, written `"+5%"`, `"-5%"`, `"50%"`, `"mute"`, `"unmute"` or
/// `"toggle_mute"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum VolumeChange {
    Up(u8),
    Down(u8),
    Set(u8),
    Mute,
    Unmute,
    ToggleMute,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "changement de volume invalide « {0} » : \"+5%\", \"-5%\", \"50%\", \"mute\", \"unmute\" ou \"toggle_mute\" attendu"
)]
pub struct ParseVolumeError(String);

impl FromStr for VolumeChange {
    type Err = ParseVolumeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || ParseVolumeError(s.to_owned());
        let t = s.trim();
        match t {
            "mute" => return Ok(Self::Mute),
            "unmute" => return Ok(Self::Unmute),
            "toggle_mute" => return Ok(Self::ToggleMute),
            _ => {}
        }
        let percent = |n: &str| -> Result<u8, ParseVolumeError> {
            n.trim()
                .strip_suffix('%')
                .unwrap_or(n.trim())
                .trim()
                .parse::<u8>()
                .ok()
                .filter(|n| *n <= 100)
                .ok_or_else(err)
        };
        if let Some(n) = t.strip_prefix('+') {
            Ok(Self::Up(percent(n)?))
        } else if let Some(n) = t.strip_prefix('-') {
            Ok(Self::Down(percent(n)?))
        } else if t.ends_with('%') {
            Ok(Self::Set(percent(t)?))
        } else {
            Err(err())
        }
    }
}

impl fmt::Display for VolumeChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Up(n) => write!(f, "+{n}%"),
            Self::Down(n) => write!(f, "-{n}%"),
            Self::Set(n) => write!(f, "{n}%"),
            Self::Mute => f.write_str("mute"),
            Self::Unmute => f.write_str("unmute"),
            Self::ToggleMute => f.write_str("toggle_mute"),
        }
    }
}

impl TryFrom<String> for VolumeChange {
    type Error = ParseVolumeError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<VolumeChange> for String {
    fn from(v: VolumeChange) -> String {
        v.to_string()
    }
}

/// The window that has the keyboard focus.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowInfo {
    /// Window class, e.g. `firefox`, `org.kde.dolphin`.
    pub class: String,
    /// Desktop entry name without `.desktop`, e.g. `org.kde.kate`; may be empty.
    pub desktop_file: String,
    pub title: String,
    pub pid: u32,
}

impl WindowInfo {
    /// Whether `pattern` names this window's application: its class or desktop
    /// entry, compared without case, or the last part of a reverse-DNS name
    /// (`kate` matches `org.kde.kate`).
    pub fn matches(&self, pattern: &str) -> bool {
        let p = pattern.trim().to_lowercase();
        if p.is_empty() {
            return false;
        }
        [&self.class, &self.desktop_file].iter().any(|name| {
            let n = name.to_lowercase();
            n == p || n.rsplit('.').next() == Some(p.as_str())
        })
    }
}

/// A program that keeps the computer from going to sleep (suspend), in the
/// order the desktop reports them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SleepInhibitor {
    /// The program's name, e.g. `firefox`.
    pub app: String,
    /// Why it blocks, as the program says it: « Lecture vidéo en cours ».
    pub reason: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_changes_roundtrip() {
        for s in ["+5%", "-10%", "50%", "mute", "unmute", "toggle_mute"] {
            let v: VolumeChange = s.parse().unwrap();
            assert_eq!(v.to_string(), s);
        }
        assert_eq!("+ 5".parse::<VolumeChange>(), Ok(VolumeChange::Up(5)));
        assert!("150%".parse::<VolumeChange>().is_err());
        assert!("louder".parse::<VolumeChange>().is_err());
        assert!("5".parse::<VolumeChange>().is_err(), "a level needs its %");
    }

    #[test]
    fn windows_match_class_or_desktop_entry() {
        let w = WindowInfo {
            class: "org.kde.kate".into(),
            desktop_file: "org.kde.kate".into(),
            title: "notes.txt — Kate".into(),
            pid: 42,
        };
        assert!(w.matches("kate"));
        assert!(w.matches("Org.KDE.Kate"));
        assert!(!w.matches("kde"));
        assert!(!w.matches(""));
        let code = WindowInfo {
            class: "code-oss".into(),
            ..Default::default()
        };
        assert!(code.matches("code-oss"));
        assert!(!code.matches("code"));
    }
}
