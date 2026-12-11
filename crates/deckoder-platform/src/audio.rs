//! Volume of the default output and input, through WirePlumber's `wpctl`.

use std::collections::HashMap;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use deckoder_model::{AudioDevice, VolumeChange};

/// Volume level (1.0 = 100 %) and mute state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Volume {
    pub level: f32,
    pub muted: bool,
}

/// Scripts may read the volume at every tick: `wpctl` runs at most this often.
const CACHE_FOR: Duration = Duration::from_millis(200);

type Cache = HashMap<AudioDevice, (Instant, Option<Volume>)>;
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

fn target(device: AudioDevice) -> &'static str {
    match device {
        AudioDevice::Output => "@DEFAULT_AUDIO_SINK@",
        AudioDevice::Input => "@DEFAULT_AUDIO_SOURCE@",
    }
}

/// `wpctl` arguments for a change. Raising stops at 100 %.
pub fn change_args(device: AudioDevice, change: VolumeChange) -> Vec<String> {
    let t = target(device).to_owned();
    let v = |s: String| vec!["set-volume".into(), "-l".into(), "1.0".into(), t.clone(), s];
    let m = |s: &str| vec!["set-mute".into(), t.clone(), s.into()];
    match change {
        VolumeChange::Up(n) => v(format!("{n}%+")),
        VolumeChange::Down(n) => v(format!("{n}%-")),
        VolumeChange::Set(n) => v(format!("{n}%")),
        VolumeChange::Mute => m("1"),
        VolumeChange::Unmute => m("0"),
        VolumeChange::ToggleMute => m("toggle"),
    }
}

pub fn set(device: AudioDevice, change: VolumeChange) -> Result<(), String> {
    let out = Command::new("wpctl")
        .args(change_args(device, change))
        .output()
        .map_err(|e| format!("wpctl introuvable (WirePlumber) : {e}"))?;
    if let Some(c) = CACHE.lock().unwrap().as_mut() {
        c.remove(&device);
    }
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "wpctl : {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

pub fn get(device: AudioDevice) -> Option<Volume> {
    let mut cache = CACHE.lock().unwrap();
    let cache = cache.get_or_insert_with(HashMap::new);
    if let Some((at, v)) = cache.get(&device)
        && at.elapsed() < CACHE_FOR
    {
        return *v;
    }
    let v = read(device);
    cache.insert(device, (Instant::now(), v));
    v
}

fn read(device: AudioDevice) -> Option<Volume> {
    let out = Command::new("wpctl")
        .args(["get-volume", target(device)])
        .output()
        .ok()?;
    parse(&String::from_utf8_lossy(&out.stdout))
}

/// `Volume: 0.48` or `Volume: 0.48 [MUTED]`.
fn parse(s: &str) -> Option<Volume> {
    let rest = s.trim().strip_prefix("Volume:")?.trim();
    let mut parts = rest.split_whitespace();
    let level = parts.next()?.parse().ok()?;
    Some(Volume {
        level,
        muted: rest.contains("[MUTED]"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wpctl_output() {
        assert_eq!(
            parse("Volume: 0.48\n"),
            Some(Volume {
                level: 0.48,
                muted: false
            })
        );
        assert_eq!(parse("Volume: 1.00 [MUTED]").map(|v| v.muted), Some(true));
        assert_eq!(parse("error"), None);
    }

    #[test]
    fn builds_wpctl_arguments() {
        assert_eq!(
            change_args(AudioDevice::Output, VolumeChange::Up(5)),
            ["set-volume", "-l", "1.0", "@DEFAULT_AUDIO_SINK@", "5%+"]
        );
        assert_eq!(
            change_args(AudioDevice::Input, VolumeChange::ToggleMute),
            ["set-mute", "@DEFAULT_AUDIO_SOURCE@", "toggle"]
        );
    }
}

#[cfg(test)]
mod live {
    /// Reads (never changes) the volume: `cargo test -p deckoder-platform -- --ignored`.
    #[test]
    #[ignore]
    fn reads_the_volume() {
        let v = super::get(deckoder_model::AudioDevice::Output).expect("wpctl");
        println!("volume : {v:?}");
        assert_eq!(
            super::get(deckoder_model::AudioDevice::Output),
            Some(v),
            "cached"
        );
    }
}
