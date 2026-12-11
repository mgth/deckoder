//! Windows on KDE Plasma (Wayland), through KWin scripts.
//!
//! The daemon owns a D-Bus service. A KWin script loaded at start calls it each
//! time a window gets the focus. To bring a program's window to the front, a
//! one-shot script looks for it, acts, and reports back through the same service.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use deckoder_model::WindowInfo;
use zbus::blocking::Connection;

pub const BUS_NAME: &str = "org.deckoder.Deckoderd";
const OBJECT_PATH: &str = "/org/deckoder/Deckoderd";
const KWIN: &str = "org.kde.KWin";
const FOCUS_PLUGIN: &str = "deckoder-focus";
/// How long a one-shot script may take to answer.
const REPLY_TIMEOUT: Duration = Duration::from_millis(800);

type Pending = Arc<Mutex<HashMap<String, Sender<String>>>>;

/// What a request to bring a program forward did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAction {
    Activated,
    Minimized,
    NotFound,
}

struct Service {
    windows: Sender<Option<WindowInfo>>,
    pending: Pending,
}

#[zbus::interface(name = "org.deckoder.Deckoderd")]
impl Service {
    /// Called by the focus script; an empty class means no window has the focus.
    fn window_activated(&self, class: String, desktop_file: String, title: String, pid: String) {
        let w = (!class.is_empty() || !desktop_file.is_empty()).then(|| WindowInfo {
            class,
            desktop_file,
            title,
            pid: pid.parse().unwrap_or(0),
        });
        let _ = self.windows.send(w);
    }

    /// Called by a one-shot script with its outcome.
    fn script_result(&self, token: String, result: String) {
        if let Some(tx) = self.pending.lock().unwrap().remove(&token) {
            let _ = tx.send(result);
        }
    }
}

pub struct KWin {
    conn: Connection,
    dir: PathBuf,
    pending: Pending,
    counter: AtomicU64,
}

impl KWin {
    /// Registers the service and loads the focus script. Focus changes are sent
    /// to `windows`, starting with the window that has the focus now.
    pub fn start(windows: Sender<Option<WindowInfo>>) -> Result<KWin, String> {
        let pending: Pending = Arc::default();
        let service = Service {
            windows,
            pending: pending.clone(),
        };
        let conn = zbus::blocking::connection::Builder::session()
            .and_then(|b| b.name(BUS_NAME))
            .and_then(|b| b.serve_at(OBJECT_PATH, service))
            .and_then(|b| b.build())
            .map_err(|e| format!("service D-Bus {BUS_NAME} : {e}"))?;
        // KWin runs the scripts it is given: they are written where only the
        // user can write, never in a shared directory.
        let dir =
            deckoder_model::runtime::runtime_dir().map_err(|e| format!("scripts KWin : {e}"))?;
        let kwin = KWin {
            conn,
            dir,
            pending,
            counter: AtomicU64::new(0),
        };
        let path = kwin.dir.join("focus.js");
        std::fs::write(&path, focus_script()).map_err(|e| e.to_string())?;
        kwin.load(&path, FOCUS_PLUGIN)?;
        Ok(kwin)
    }

    /// Brings forward the window of a program: one of `pids`, or whose class or
    /// desktop entry is in `names`. With `toggle`, a program already in front is
    /// minimised instead.
    pub fn activate(
        &self,
        pids: &[u32],
        names: &[String],
        toggle: bool,
    ) -> Result<WindowAction, String> {
        let token = format!(
            "{}-{}",
            std::process::id(),
            self.counter.fetch_add(1, Ordering::Relaxed)
        );
        let params = serde_json::json!({
            "token": token,
            "pids": pids,
            "names": names.iter().map(|n| n.to_lowercase()).collect::<Vec<_>>(),
            "toggle": toggle,
        });
        let plugin = format!("deckoder-activate-{token}");
        let path = self.dir.join(format!("{plugin}.js"));
        std::fs::write(&path, activate_script(&params)).map_err(|e| e.to_string())?;
        let (tx, rx) = channel();
        self.pending.lock().unwrap().insert(token.clone(), tx);
        let loaded = self.load(&path, &plugin);
        let reply = loaded.and_then(|()| {
            rx.recv_timeout(REPLY_TIMEOUT)
                .map_err(|_| "KWin n'a pas répondu".to_string())
        });
        self.pending.lock().unwrap().remove(&token);
        self.unload(&plugin);
        let _ = std::fs::remove_file(&path);
        match reply?.as_str() {
            "activated" => Ok(WindowAction::Activated),
            "minimized" => Ok(WindowAction::Minimized),
            _ => Ok(WindowAction::NotFound),
        }
    }

    fn load(&self, path: &std::path::Path, plugin: &str) -> Result<(), String> {
        self.unload(plugin);
        let id: i32 = self
            .conn
            .call_method(
                Some(KWIN),
                "/Scripting",
                Some("org.kde.kwin.Scripting"),
                "loadScript",
                &(path.to_string_lossy().as_ref(), plugin),
            )
            .and_then(|r| r.body().deserialize())
            .map_err(|e| format!("KWin : chargement du script impossible : {e}"))?;
        if id < 0 {
            return Err(format!("KWin a refusé le script {}", path.display()));
        }
        self.conn
            .call_method(
                Some(KWIN),
                format!("/Scripting/Script{id}").as_str(),
                Some("org.kde.kwin.Script"),
                "run",
                &(),
            )
            .map_err(|e| format!("KWin : lancement du script impossible : {e}"))?;
        Ok(())
    }

    fn unload(&self, plugin: &str) {
        let _ = self.conn.call_method(
            Some(KWIN),
            "/Scripting",
            Some("org.kde.kwin.Scripting"),
            "unloadScript",
            &(plugin,),
        );
    }
}

impl Drop for KWin {
    fn drop(&mut self) {
        self.unload(FOCUS_PLUGIN);
        let _ = std::fs::remove_file(self.dir.join("focus.js"));
    }
}

/// `callDBus` towards the daemon's service.
fn call(method: &str, args: &str) -> String {
    format!(r#"callDBus("{BUS_NAME}", "{OBJECT_PATH}", "{BUS_NAME}", "{method}", {args});"#)
}

fn focus_script() -> String {
    let report = call(
        "WindowActivated",
        r#"w ? String(w.resourceClass) : "", w ? String(w.desktopFileName) : "", w ? String(w.caption) : "", w ? String(w.pid) : "0""#,
    );
    format!(
        r#"// Deckoder : signale au démon la fenêtre qui a le focus.
function report(w) {{
    {report}
}}
workspace.windowActivated.connect(report);
report(workspace.activeWindow);
"#
    )
}

fn activate_script(params: &serde_json::Value) -> String {
    let reply = call("ScriptResult", "want.token, result");
    format!(
        r#"// Deckoder : met au premier plan la fenêtre d'un programme.
(function () {{
    const want = {params};
    function matches(w) {{
        if (!w || !w.normalWindow) return false;
        if (want.pids.indexOf(w.pid) >= 0) return true;
        const c = String(w.resourceClass).toLowerCase();
        const d = String(w.desktopFileName).toLowerCase();
        return want.names.some(n => n === c || n === d || d.endsWith("." + n));
    }}
    const wins = workspace.windowList().filter(matches);
    let result = "none";
    if (wins.length > 0) {{
        const active = workspace.activeWindow;
        if (want.toggle && matches(active)) {{
            active.minimized = true;
            result = "minimized";
        }} else {{
            // The list goes from the bottom of the stack to the top.
            const w = wins[wins.length - 1];
            w.minimized = false;
            workspace.activeWindow = w;
            result = "activated";
        }}
    }}
    {reply}
}})();
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a Plasma session: `cargo test -p deckoder-platform -- --ignored`.
    /// Loads the focus script, prints the window that has the focus, unloads it.
    #[test]
    #[ignore]
    fn reports_the_focused_window() {
        let (tx, rx) = channel();
        let kwin = KWin::start(tx).expect("KWin");
        let w = rx.recv_timeout(Duration::from_secs(3)).expect("no report");
        println!("fenêtre active : {w:?}");
        // A request for a program that has no window changes nothing.
        let r = kwin
            .activate(&[], &["deckoder-no-such-program".into()], false)
            .unwrap();
        assert_eq!(r, WindowAction::NotFound);
        drop(kwin);
    }

    #[test]
    fn scripts_embed_the_request() {
        let p =
            serde_json::json!({"token": "1-2", "pids": [42], "names": ["kate"], "toggle": true});
        let s = activate_script(&p);
        assert!(s.contains(r#""token":"1-2""#), "{s}");
        assert!(s.contains(r#"callDBus("org.deckoder.Deckoderd", "/org/deckoder/Deckoderd", "org.deckoder.Deckoderd", "ScriptResult", want.token, result);"#));
        assert!(focus_script().contains("workspace.windowActivated.connect(report);"));
    }
}
