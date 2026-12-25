//! Services the engine needs from the operating system: programs, windows
//! (KWin), keystrokes (uinput), audio (PipeWire), the session lock and sleep
//! inhibitors.

pub mod audio;
pub mod keys;
pub mod kwin;
pub mod power;
pub mod secrets;
pub mod session;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use deckoder_model::{AudioDevice, LaunchMode, SleepInhibitor, VolumeChange};

pub use audio::Volume;
pub use keys::Layout;
pub use kwin::{KWin, WindowAction};

#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("impossible de lancer « {program} » : {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{0}")]
    Keys(String),
    #[error("{0}")]
    Audio(String),
    #[error("session verrouillée : « {0} » ignoré")]
    Locked(String),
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
    /// Presses key combinations: `"ctrl+shift+t"`, `"ctrl+k ctrl+c"`.
    fn keys(&self, spec: &str) -> Result<(), PlatformError>;
    /// Types a text with the keyboard layout.
    fn type_text(&self, text: &str) -> Result<(), PlatformError>;
    fn set_volume(&self, device: AudioDevice, change: VolumeChange) -> Result<(), PlatformError>;
    fn volume(&self, device: AudioDevice) -> Option<Volume>;
    /// The value of a secret of the desktop's keyring, never asking the user.
    fn secret(&self, name: &str) -> Result<Option<String>, String> {
        secrets::get(name)
    }
    /// The programs that keep the computer from going to sleep, the first one
    /// first; `None` while unknown. Reading changes nothing.
    fn sleep_inhibitors(&self) -> Option<Vec<SleepInhibitor>> {
        power::inhibitors()
    }
}

impl<T: Platform + Sync> Platform for std::sync::Arc<T> {
    fn launch(&self, req: &LaunchRequest) -> Result<(), PlatformError> {
        (**self).launch(req)
    }
    fn open(&self, target: &str) -> Result<(), PlatformError> {
        (**self).open(target)
    }
    fn keys(&self, spec: &str) -> Result<(), PlatformError> {
        (**self).keys(spec)
    }
    fn type_text(&self, text: &str) -> Result<(), PlatformError> {
        (**self).type_text(text)
    }
    fn set_volume(&self, device: AudioDevice, change: VolumeChange) -> Result<(), PlatformError> {
        (**self).set_volume(device, change)
    }
    fn volume(&self, device: AudioDevice) -> Option<Volume> {
        (**self).volume(device)
    }
    fn secret(&self, name: &str) -> Result<Option<String>, String> {
        (**self).secret(name)
    }
    fn sleep_inhibitors(&self) -> Option<Vec<SleepInhibitor>> {
        (**self).sleep_inhibitors()
    }
}

/// The real desktop: processes detached from the daemon, KWin for windows when
/// available, a virtual keyboard created on first use, `wpctl` for audio.
pub struct SystemPlatform {
    kwin: Option<KWin>,
    layout: Mutex<Layout>,
    keyboard: Mutex<Option<keys::Keyboard>>,
    /// While the session is locked nothing is launched, opened or typed, whoever
    /// asks: a second guard behind the engine's, set before the engine exists.
    locked: AtomicBool,
}

impl Default for SystemPlatform {
    fn default() -> Self {
        Self::new(None, Layout::detect(&Default::default()))
    }
}

impl SystemPlatform {
    pub fn new(kwin: Option<KWin>, layout: Layout) -> Self {
        Self {
            kwin,
            layout: Mutex::new(layout),
            keyboard: Mutex::new(None),
            locked: AtomicBool::new(false),
        }
    }

    /// Refuses (or allows again) launches, openings and keystrokes.
    pub fn set_locked(&self, locked: bool) {
        self.locked.store(locked, Ordering::SeqCst);
    }

    fn unless_locked(&self, what: &str) -> Result<(), PlatformError> {
        if self.locked.load(Ordering::SeqCst) {
            return Err(PlatformError::Locked(what.to_owned()));
        }
        Ok(())
    }

    /// Changes the keyboard layout; the virtual keyboard follows at next use.
    pub fn set_layout(&self, layout: Layout) {
        let mut l = self.layout.lock().unwrap();
        if *l != layout {
            *l = layout;
            *self.keyboard.lock().unwrap() = None;
        }
    }

    fn with_keyboard<R>(
        &self,
        f: impl FnOnce(&mut keys::Keyboard) -> Result<R, String>,
    ) -> Result<R, PlatformError> {
        let mut kb = self.keyboard.lock().unwrap();
        if kb.is_none() {
            let layout = self.layout.lock().unwrap().clone();
            *kb = Some(keys::Keyboard::new(&layout).map_err(PlatformError::Keys)?);
        }
        f(kb.as_mut().expect("created above")).map_err(PlatformError::Keys)
    }

    /// Brings the program's window forward if there is one. Returns whether it
    /// was handled (nothing to start).
    fn bring_forward(&self, req: &LaunchRequest, program: &Path) -> bool {
        let pids = running_pids(program);
        let Some(kwin) = &self.kwin else {
            if !pids.is_empty() {
                tracing::info!("{} tourne déjà : pas de nouvelle instance", req.program);
            }
            return !pids.is_empty();
        };
        let names = window_names(program);
        match kwin.activate(&pids, &names, req.mode == LaunchMode::Toggle) {
            Ok(WindowAction::Activated) => {
                tracing::debug!("{} mis au premier plan", req.program);
                true
            }
            Ok(WindowAction::Minimized) => {
                tracing::debug!("{} réduit", req.program);
                true
            }
            // Running without a window (in the tray): starting it again lets a
            // single-instance program show its window.
            Ok(WindowAction::NotFound) => false,
            Err(e) => {
                tracing::warn!("{e}");
                !pids.is_empty()
            }
        }
    }
}

impl Platform for SystemPlatform {
    fn launch(&self, req: &LaunchRequest) -> Result<(), PlatformError> {
        self.unless_locked(&req.program)?;
        let program = expand(&req.program);
        if req.mode != LaunchMode::Multiple && self.bring_forward(req, &program) {
            return Ok(());
        }
        let mut cmd = Command::new(&program);
        cmd.args(req.args.iter().map(|a| expand_arg(a)));
        if let Some(dir) = &req.working_dir {
            cmd.current_dir(expand(dir));
        }
        spawn_detached(cmd, &req.program)
    }

    fn open(&self, target: &str) -> Result<(), PlatformError> {
        self.unless_locked(target)?;
        let mut cmd = Command::new("xdg-open");
        cmd.arg(open_target(target));
        spawn_detached(cmd, "xdg-open")
    }

    fn keys(&self, spec: &str) -> Result<(), PlatformError> {
        self.unless_locked(spec)?;
        self.with_keyboard(|kb| {
            let strokes = kb.keymap().combos(spec)?;
            kb.send(&strokes)
        })
    }

    fn type_text(&self, text: &str) -> Result<(), PlatformError> {
        self.unless_locked("texte")?;
        self.with_keyboard(|kb| {
            let strokes = kb.keymap().text(text)?;
            kb.send(&strokes)
        })
    }

    fn set_volume(&self, device: AudioDevice, change: VolumeChange) -> Result<(), PlatformError> {
        audio::set(device, change).map_err(PlatformError::Audio)
    }

    fn volume(&self, device: AudioDevice) -> Option<Volume> {
        audio::get(device)
    }
}

/// Records requests instead of running them: for tests and dry runs. The volume
/// is read from the system, which changes nothing.
#[derive(Default)]
pub struct RecordingPlatform {
    pub launched: Mutex<Vec<LaunchRequest>>,
    pub opened: Mutex<Vec<String>>,
    /// Key combinations and typed texts (`type:` prefix).
    pub keys: Mutex<Vec<String>>,
    pub volume_changes: Mutex<Vec<(AudioDevice, VolumeChange)>>,
    /// Replaces the keyring when set (tests); otherwise secrets are read from
    /// it, which changes nothing.
    pub secrets: Mutex<Option<std::collections::HashMap<String, String>>>,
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

    fn keys(&self, spec: &str) -> Result<(), PlatformError> {
        self.keys.lock().unwrap().push(spec.to_owned());
        Ok(())
    }

    fn type_text(&self, text: &str) -> Result<(), PlatformError> {
        self.keys.lock().unwrap().push(format!("type:{text}"));
        Ok(())
    }

    fn set_volume(&self, device: AudioDevice, change: VolumeChange) -> Result<(), PlatformError> {
        self.volume_changes.lock().unwrap().push((device, change));
        Ok(())
    }

    fn volume(&self, device: AudioDevice) -> Option<Volume> {
        audio::get(device)
    }

    fn secret(&self, name: &str) -> Result<Option<String>, String> {
        match &*self.secrets.lock().unwrap() {
            Some(map) => Ok(map.get(name).cloned()),
            None => secrets::get(name),
        }
    }
}

/// Starts `cmd` in its own process group so that it outlives the daemon, and reaps it
/// from a thread so that it does not stay a zombie.
///
/// Under systemd the daemon is a service, and anything it starts would belong to the
/// service's control group: stopping the service would kill it. The program then gets
/// its own scope, `app-deckoder-<name>-<n>.scope`, as KDE's launcher does.
fn spawn_detached(cmd: Command, name: &str) -> Result<(), PlatformError> {
    use std::os::unix::process::CommandExt;
    let mut cmd = if std::env::var_os("INVOCATION_ID").is_some() && has_systemd_run() {
        in_scope(&cmd, &scope_name(name))
    } else {
        cmd
    };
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

/// Version of `systemd-run` (`systemd 262 (262.2-1-arch)`), asked once.
fn systemd_version() -> Option<u32> {
    static VERSION: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *VERSION.get_or_init(|| {
        let out = Command::new("systemd-run")
            .arg("--version")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    })
}

fn has_systemd_run() -> bool {
    static FOUND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FOUND.get_or_init(|| {
        std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|d| d.join("systemd-run").is_file())
        })
    })
}

/// `app-deckoder-<name>-<n>.scope`, `name` reduced to the characters a unit name
/// keeps as they are (`-` separates the fields, so it becomes `_` too).
fn scope_name(program: &str) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let base = Path::new(program)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("app-deckoder-{base}-{}{n}.scope", std::process::id())
}

/// `cmd` run by `systemd-run --scope`, which moves itself into a new scope and then
/// executes the program: same process, same environment and directory.
fn in_scope(cmd: &Command, unit: &str) -> Command {
    scope_command(cmd, unit, systemd_version())
}

/// [`in_scope`] for the given version of systemd, `None` if unknown.
fn scope_command(cmd: &Command, unit: &str, systemd: Option<u32>) -> Command {
    let mut out = Command::new("systemd-run");
    out.args(["--user", "--scope", "--quiet", "--collect"]);
    // Since systemd 254, `systemd-run --scope` expands `${VAR}` and `$VAR` in
    // the command it runs: the arguments are final (a URL's `${…}` included).
    // Older versions neither expand nor know the option.
    if systemd.is_none_or(|v| v >= 254) {
        out.arg("--expand-environment=no");
    }
    out.arg(format!("--unit={unit}"))
        .arg("--")
        .arg(cmd.get_program())
        .args(cmd.get_args());
    if let Some(dir) = cmd.get_current_dir() {
        out.current_dir(dir);
    }
    out
}

/// Whether `s` starts with a URI scheme (`https:`, `mailto:`, `file:`): a URL,
/// passed on as written. A path (`~/…`, `/…`, `$VAR/…`, `./…`) has none.
fn has_uri_scheme(s: &str) -> bool {
    let Some((scheme, _)) = s.split_once(':') else {
        return false;
    };
    // At least two characters, so that a drive-like `c:` stays a path.
    scheme.len() >= 2
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// What `xdg-open` gets: a URL as written (`$filter` is part of an OData
/// query, not a variable), a path with `~` and variables expanded.
fn open_target(target: &str) -> std::ffi::OsString {
    if has_uri_scheme(target) {
        target.into()
    } else {
        expand(target).into_os_string()
    }
}

/// A program argument: expanded, unless it is a URL (`scheme://…`), such as the
/// page given to a browser.
fn expand_arg(arg: &str) -> std::ffi::OsString {
    match arg.split_once("://") {
        Some((scheme, _)) if has_uri_scheme(&format!("{scheme}:")) => arg.into(),
        _ => expand(arg).into_os_string(),
    }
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
    for file in desktop_files() {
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
    best
}

/// Names a program's windows may have: its executable name, and the desktop
/// entries that start it (file name, `StartupWMClass`). Compared without case.
pub fn window_names(program: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let Some(name) = program.file_name().and_then(|n| n.to_str()) else {
        return names;
    };
    names.push(name.to_lowercase());
    let target = which(program).and_then(|p| p.canonicalize().ok());
    for file in desktop_files() {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let Some((exec, _)) = desktop_exec_and_icon(&text) else {
            continue;
        };
        let exec_path = PathBuf::from(&exec);
        let same = exec_path.file_name().is_some_and(|n| n == name)
            || (target.is_some()
                && which(&exec_path).and_then(|p| p.canonicalize().ok()) == target);
        if !same {
            continue;
        }
        if let Some(stem) = file.file_stem().and_then(|s| s.to_str()) {
            names.push(stem.to_lowercase());
        }
        if let Some(class) = desktop_key(&text, "StartupWMClass") {
            names.push(class.to_lowercase());
        }
    }
    names.sort();
    names.dedup();
    names
}

/// Every desktop file, most specific directories first.
fn desktop_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in application_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "desktop"))
            .collect();
        files.sort();
        out.extend(files);
    }
    out
}

/// A key of the `[Desktop Entry]` group.
fn desktop_key(text: &str, key: &str) -> Option<String> {
    let mut in_entry = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
        } else if in_entry
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == key
        {
            return Some(v.trim().to_owned());
        }
    }
    None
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

/// Processes running `program` (compared by executable name).
fn running_pids(program: &Path) -> Vec<u32> {
    let Some(name) = program.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    // `comm` is truncated to 15 bytes; argv[0] catches longer names and scripts.
    let comm_name: String = name.chars().take(15).collect();
    entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let dir = e.path();
            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
            let comm_matches =
                std::fs::read_to_string(dir.join("comm")).is_ok_and(|c| c.trim_end() == comm_name);
            let matches = comm_matches
                || std::fs::read(dir.join("cmdline")).is_ok_and(|c| {
                    let argv0 = c.split(|b| *b == 0).next().unwrap_or_default();
                    Path::new(std::ffi::OsStr::from_bytes_compat(argv0)).file_name()
                        == Some(name.as_ref())
                });
            matches.then_some(pid)
        })
        .collect()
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
    fn programs_get_their_own_scope_under_systemd() {
        let name = scope_name("~/bin/my-tool v2");
        assert!(name.starts_with("app-deckoder-my_tool_v2-"), "{name}");
        assert!(name.ends_with(".scope"));
        assert_ne!(
            name,
            scope_name("~/bin/my-tool v2"),
            "each launch has its own scope"
        );

        let mut cmd = Command::new("code");
        cmd.args(["-n", "~/dev"]).current_dir("/srv");
        let scoped = scope_command(&cmd, "app-deckoder-code-1.scope", Some(262));
        assert_eq!(scoped.get_program(), "systemd-run");
        let args = |c: &Command| -> Vec<String> {
            c.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let old = scope_command(&cmd, "app-deckoder-code-1.scope", Some(252));
        assert!(!args(&old).contains(&"--expand-environment=no".to_owned()));
        assert_eq!(
            args(&scoped),
            [
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--expand-environment=no",
                "--unit=app-deckoder-code-1.scope",
                "--",
                "code",
                "-n",
                "~/dev"
            ]
        );
        assert_eq!(scoped.get_current_dir(), Some(Path::new("/srv")));
    }

    /// Whether the user's service manager runs and can start scopes, asked
    /// without `systemd-run`: its refusing our command must fail the test, not
    /// skip it.
    fn user_manager_running() -> bool {
        let Ok(out) = Command::new("systemctl")
            .args(["--user", "is-system-running"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        // `degraded` (a unit failed) exits nonzero but starts scopes all the same.
        matches!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "running" | "degraded" | "starting"
        )
    }

    /// Through a real `systemd-run --scope`, when the user's service manager is
    /// there: the command succeeds and a URL reaches the program unchanged.
    #[test]
    fn scope_keeps_arguments_literal() {
        if !has_systemd_run() || !user_manager_running() {
            // No user service manager here (a CI container…).
            eprintln!("pas de gestionnaire de services utilisateur : test sauté");
            return;
        }
        let url = "https://srv/api?$filter=a&x=${DECKODER_SCOPE_T}&y=$DECKODER_SCOPE_T";
        let mut cmd = Command::new("printf");
        cmd.args(["%s", url]);
        let mut scoped = in_scope(&cmd, &scope_name("printf"));
        scoped.env("DECKODER_SCOPE_T", "OUPS").stdin(Stdio::null());
        let out = scoped.output().expect("systemd-run starts");
        assert!(
            out.status.success(),
            "systemd-run refused the command ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), url);
    }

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
    fn urls_are_not_expanded() {
        // SAFETY: tests in this module do not read these variables concurrently.
        unsafe {
            std::env::set_var("HOME", "/home/x");
            std::env::set_var("filter", "OUPS");
        }
        let odata = "https://srv/api/Items?$filter=Name eq 'a'&${filter}";
        assert_eq!(open_target(odata), odata);
        assert_eq!(
            open_target("mailto:a@b.c?subject=$filter"),
            "mailto:a@b.c?subject=$filter"
        );
        assert_eq!(open_target("~/Documents/$filter"), "/home/x/Documents/OUPS");
        assert_eq!(open_target("/srv/$filter"), "/srv/OUPS");
        // The page appended to a custom browser's arguments stays literal; the
        // configured arguments are still expanded.
        assert_eq!(expand_arg(odata), odata);
        assert_eq!(expand_arg("--profile=~/p"), "--profile=~/p");
        assert_eq!(expand_arg("~/p/$filter"), "/home/x/p/OUPS");
        assert!(!has_uri_scheme("c:\\x") && !has_uri_scheme("$HOME:x") && !has_uri_scheme("./a:b"));
    }

    #[test]
    fn nothing_runs_while_locked() {
        let p = SystemPlatform::new(None, Layout::detect(&Default::default()));
        p.set_locked(true);
        let req = LaunchRequest {
            program: "/nonexistent/deckoder-test".into(),
            args: vec![],
            mode: LaunchMode::Multiple,
            working_dir: None,
        };
        assert!(matches!(p.launch(&req), Err(PlatformError::Locked(_))));
        assert!(matches!(
            p.open("https://example.org"),
            Err(PlatformError::Locked(_))
        ));
        assert!(matches!(p.keys("ctrl+c"), Err(PlatformError::Locked(_))));
        assert!(matches!(p.type_text("abc"), Err(PlatformError::Locked(_))));
        p.set_locked(false);
        assert!(p.unless_locked("x").is_ok());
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

    /// Depends on the installed applications: `-- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn lists_window_names() {
        for p in ["dolphin", "firefox", "code", "kate"] {
            println!("{p} → {:?}", window_names(&expand(p)));
        }
    }

    #[test]
    fn reads_desktop_keys() {
        let text = "[Desktop Entry]\nExec=code\nStartupWMClass=Code\n[Desktop Action x]\nStartupWMClass=y\n";
        assert_eq!(desktop_key(text, "StartupWMClass").as_deref(), Some("Code"));
        assert_eq!(desktop_key(text, "Icon"), None);
    }

    #[test]
    fn finds_own_process() {
        let me = std::env::current_exe().unwrap();
        assert!(running_pids(&me).contains(&std::process::id()));
        assert!(running_pids(Path::new("/nonexistent/deckoder-no-such-program")).is_empty());
    }
}
