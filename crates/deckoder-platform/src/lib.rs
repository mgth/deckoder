//! Services the engine needs from the operating system.
//!
//! Step 1 covers launching programs and opening URLs. Bringing an existing window to
//! the front (`single` / `toggle` modes), keystrokes and audio come with the KDE
//! backend.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use deckoder_model::LaunchMode;

#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("impossible de lancer « {program} » : {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
}

/// A program start request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchRequest {
    pub program: String,
    pub args: Vec<String>,
    pub mode: LaunchMode,
    pub working_dir: Option<String>,
}

pub trait Platform: Send {
    fn launch(&self, req: &LaunchRequest) -> Result<(), PlatformError>;
    /// Opens a URL or file with the default application.
    fn open(&self, target: &str) -> Result<(), PlatformError>;
}

impl<T: Platform + Sync> Platform for std::sync::Arc<T> {
    fn launch(&self, req: &LaunchRequest) -> Result<(), PlatformError> {
        (**self).launch(req)
    }

    fn open(&self, target: &str) -> Result<(), PlatformError> {
        (**self).open(target)
    }
}

/// Starts real processes, detached from the daemon.
#[derive(Default)]
pub struct SystemPlatform;

impl Platform for SystemPlatform {
    fn launch(&self, req: &LaunchRequest) -> Result<(), PlatformError> {
        let program = expand(&req.program);
        if req.mode != LaunchMode::Multiple && is_running(&program) {
            // TODO(KDE backend): bring its window to the front, or minimise it in
            // toggle mode.
            tracing::info!("{} tourne déjà : pas de nouvelle instance", req.program);
            return Ok(());
        }
        let mut cmd = Command::new(&program);
        cmd.args(req.args.iter().map(|a| expand(a)));
        if let Some(dir) = &req.working_dir {
            cmd.current_dir(expand(dir));
        }
        spawn_detached(cmd, &req.program)
    }

    fn open(&self, target: &str) -> Result<(), PlatformError> {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(expand(target).as_os_str());
        spawn_detached(cmd, "xdg-open")
    }
}

/// Records requests instead of running them: for tests and dry runs.
#[derive(Default)]
pub struct RecordingPlatform {
    pub launched: Mutex<Vec<LaunchRequest>>,
    pub opened: Mutex<Vec<String>>,
}

impl Platform for RecordingPlatform {
    fn launch(&self, req: &LaunchRequest) -> Result<(), PlatformError> {
        tracing::info!("(simulation) lancement de {} {:?}", req.program, req.args);
        self.launched.lock().unwrap().push(req.clone());
        Ok(())
    }

    fn open(&self, target: &str) -> Result<(), PlatformError> {
        tracing::info!("(simulation) ouverture de {target}");
        self.opened.lock().unwrap().push(target.to_owned());
        Ok(())
    }
}

/// Starts `cmd` in its own process group so that it outlives the daemon, and reaps it
/// from a thread so that it does not stay a zombie.
fn spawn_detached(mut cmd: Command, name: &str) -> Result<(), PlatformError> {
    use std::os::unix::process::CommandExt;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = cmd.spawn().map_err(|source| PlatformError::Spawn {
        program: name.to_owned(),
        source,
    })?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Expands a leading `~/` and `$VAR` / `${VAR}` references.
pub fn expand(s: &str) -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    let s = match s.strip_prefix("~/") {
        Some(rest) => format!("{home}/{rest}"),
        None if s == "~" => home,
        None => s.to_owned(),
    };
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let (name, tail) = if let Some(inner) = after.strip_prefix('{') {
            match inner.find('}') {
                Some(end) => (&inner[..end], &inner[end + 1..]),
                None => ("", after),
            }
        } else {
            // A variable name starts with a letter or `_`: `$5` stays literal.
            let end = if after.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
                after
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(after.len())
            } else {
                0
            };
            (&after[..end], &after[end..])
        };
        if name.is_empty() {
            out.push('$');
            rest = after;
        } else {
            out.push_str(&std::env::var(name).unwrap_or_default());
            rest = tail;
        }
    }
    out.push_str(rest);
    PathBuf::from(out)
}

/// Icon name of `program` from the desktop entries (`*.desktop`) that start it, the
/// way a launcher menu shows it. Matches the executable name, through symlinks
/// (`code` → `code-oss`) and `env VAR=… program` wrappers.
pub fn program_icon(program: &str) -> Option<String> {
    let path = expand(program);
    let name = path.file_name()?.to_str()?.to_owned();
    let target = which(&path).and_then(|p| p.canonicalize().ok());
    let mut best: Option<String> = None;
    for dir in application_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "desktop"))
            .collect();
        files.sort();
        for file in files {
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let Some((exec, icon)) = desktop_exec_and_icon(&text) else {
                continue;
            };
            let exec_path = PathBuf::from(&exec);
            let same_name = exec_path.file_name().is_some_and(|n| n == name.as_str());
            let same_target =
                target.is_some() && which(&exec_path).and_then(|p| p.canonicalize().ok()) == target;
            if same_name {
                return Some(icon);
            }
            if same_target && best.is_none() {
                best = Some(icon);
            }
        }
    }
    best
}

/// Program and icon of the `[Desktop Entry]` group of a desktop file.
fn desktop_exec_and_icon(text: &str) -> Option<(String, String)> {
    let mut in_entry = false;
    let (mut exec, mut icon) = (None, None);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some(v) = line.strip_prefix("Exec=") {
            exec.get_or_insert_with(|| {
                v.split_whitespace()
                    .find(|t| !(*t == "env" || (t.contains('=') && !t.starts_with('/'))))
                    .unwrap_or_default()
                    .trim_matches('"')
                    .to_owned()
            });
        } else if let Some(v) = line.strip_prefix("Icon=") {
            icon.get_or_insert_with(|| v.to_owned());
        }
    }
    match (exec, icon) {
        (Some(e), Some(i)) if !e.is_empty() && !i.is_empty() => Some((e, i)),
        _ => None,
    }
}

/// `applications` directories, most specific first.
fn application_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".local/share")));
    let data_dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    data_home
        .into_iter()
        .chain(
            data_dirs
                .split(':')
                .filter(|d| !d.is_empty())
                .map(PathBuf::from),
        )
        .chain(["/var/lib/flatpak/exports/share".into()])
        .map(|d| d.join("applications"))
        .collect()
}

/// Full path of a program: itself if it has a directory part, else found in `PATH`.
fn which(program: &Path) -> Option<PathBuf> {
    if program.components().count() > 1 {
        return program.is_file().then(|| program.to_path_buf());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(program))
        .find(|p| p.is_file())
}

/// Whether a process runs `program` (compared by executable name).
fn is_running(program: &Path) -> bool {
    let Some(name) = program.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    // `comm` is truncated to 15 bytes; argv[0] catches longer names and scripts.
    let comm_name: String = name.chars().take(15).collect();
    entries.filter_map(Result::ok).any(|e| {
        let dir = e.path();
        if !e
            .file_name()
            .to_str()
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
        let comm_matches =
            std::fs::read_to_string(dir.join("comm")).is_ok_and(|c| c.trim_end() == comm_name);
        comm_matches
            || std::fs::read(dir.join("cmdline")).is_ok_and(|c| {
                let argv0 = c.split(|b| *b == 0).next().unwrap_or_default();
                Path::new(std::ffi::OsStr::from_bytes_compat(argv0)).file_name()
                    == Some(name.as_ref())
            })
    })
}

trait FromBytesCompat {
    fn from_bytes_compat(b: &[u8]) -> &Self;
}

impl FromBytesCompat for std::ffi::OsStr {
    fn from_bytes_compat(b: &[u8]) -> &Self {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_home_and_vars() {
        // SAFETY: tests in this module do not read these variables concurrently.
        unsafe {
            std::env::set_var("HOME", "/home/x");
            std::env::set_var("DECKODER_T", "v");
        }
        assert_eq!(expand("~/a"), PathBuf::from("/home/x/a"));
        assert_eq!(expand("$DECKODER_T/b"), PathBuf::from("v/b"));
        assert_eq!(expand("a${DECKODER_T}c"), PathBuf::from("avc"));
        assert_eq!(expand("cost $5"), PathBuf::from("cost $5"));
    }

    #[test]
    fn reads_desktop_entries() {
        let text = "[Desktop Entry]\nName=Dolphin\nExec=env QT_QPA_PLATFORM=xcb dolphin %u\nIcon=org.kde.dolphin\n\n[Desktop Action new]\nExec=other\nIcon=x\n";
        assert_eq!(
            desktop_exec_and_icon(text),
            Some(("dolphin".into(), "org.kde.dolphin".into()))
        );
        assert_eq!(
            desktop_exec_and_icon("[Desktop Entry]\nExec=\"/opt/a b/run\" --x\nIcon=a\n")
                .map(|x| x.1),
            Some("a".into())
        );
        assert_eq!(desktop_exec_and_icon("[Desktop Entry]\nExec=a\n"), None);
    }

    #[test]
    fn finds_own_process() {
        let me = std::env::current_exe().unwrap();
        assert!(is_running(&me));
        assert!(!is_running(Path::new(
            "/nonexistent/deckoder-no-such-program"
        )));
    }
}
