//! The applications connected through their plugin: who they are, what they
//! report, which one owns the focused window, and where their commands go.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use deckoder_ipc::AppSummary;
use deckoder_ipc::apps::{
    AppEvent, ConnId, FromApp, MAX_ICON, PROTOCOL, ToApp, WireCommand, parent_pid, valid_app_name,
    valid_icon_id,
};
use deckoder_model::{AppCommand, AppContext, FocusedApp, WindowInfo};

/// Most icons a connection may have; also how many files the icon directory of
/// an application keeps, those in use aside. FreeCAD has about a thousand.
const MAX_ICONS: usize = 4096;

/// One plugin's connection.
#[derive(Default)]
struct Conn {
    pid: Option<u32>,
    /// Process that has the application's windows: `pid`, or its parent for a
    /// plugin that the application starts.
    window_pid: Option<u32>,
    /// Name and version, once it said hello.
    app: Option<(String, Option<String>)>,
    context: AppContext,
    commands: Vec<WireCommand>,
    /// Icon files by the plugin's icon id.
    icons: HashMap<String, PathBuf>,
}

/// What to answer a plugin.
#[derive(Debug, Default, PartialEq)]
pub struct Reply {
    pub send: Vec<ToApp>,
    /// Close the connection after sending.
    pub close: bool,
}

impl Reply {
    fn error(message: impl Into<String>) -> Reply {
        Reply {
            send: vec![ToApp::Error {
                message: message.into(),
            }],
            close: false,
        }
    }
}

pub struct Apps {
    /// By connection order: the last one wins among instances of an application.
    conns: BTreeMap<ConnId, Conn>,
    /// Where icons are written: `~/.cache/deckoder/apps`.
    icon_dir: Option<PathBuf>,
}

impl Apps {
    pub fn new(icon_dir: Option<PathBuf>) -> Self {
        Apps {
            conns: BTreeMap::new(),
            icon_dir,
        }
    }

    /// `~/.cache/deckoder/apps`: the directory whose SVGs the renderer
    /// refuses local files.
    pub fn default_icon_dir() -> Option<PathBuf> {
        deckoder_render::plugin_icons_dir()
    }

    pub fn handle(&mut self, event: AppEvent) -> Reply {
        match event {
            AppEvent::Connected { conn, pid } => {
                self.conns.insert(
                    conn,
                    Conn {
                        pid,
                        window_pid: pid,
                        ..Default::default()
                    },
                );
                Reply::default()
            }
            AppEvent::Disconnected { conn } => {
                if let Some((name, _)) = self.conns.remove(&conn).and_then(|c| c.app) {
                    tracing::info!("{name} : déconnecté");
                }
                Reply::default()
            }
            AppEvent::Invalid { conn, error } => {
                tracing::warn!("application {conn} : message invalide : {error}");
                Reply::error(format!("message invalide : {error}"))
            }
            AppEvent::Message { conn, message } => self.message(conn, message),
        }
    }

    fn message(&mut self, id: ConnId, message: FromApp) -> Reply {
        let icon_dir = self.icon_dir.clone();
        let Some(conn) = self.conns.get_mut(&id) else {
            return Reply::default();
        };
        match (message, &conn.app) {
            (
                FromApp::Hello {
                    app,
                    protocol,
                    version,
                    child,
                },
                None,
            ) => {
                if protocol != PROTOCOL {
                    return Reply {
                        send: vec![ToApp::Error {
                            message: format!(
                                "protocole {protocol} non pris en charge : deckoderd parle le {PROTOCOL}"
                            ),
                        }],
                        close: true,
                    };
                }
                if !valid_app_name(&app) {
                    return Reply {
                        send: vec![ToApp::Error {
                            message: format!(
                                "nom d'application invalide « {app} » : minuscules, chiffres, - et _"
                            ),
                        }],
                        close: true,
                    };
                }
                tracing::info!(
                    "{app}{} connecté (processus {})",
                    version
                        .as_deref()
                        .map(|v| format!(" {v}"))
                        .unwrap_or_default(),
                    conn.pid.map_or("?".into(), |p| p.to_string())
                );
                if child {
                    conn.window_pid = conn.pid.and_then(parent_pid);
                }
                conn.app = Some((app, version));
                Reply {
                    send: vec![ToApp::Welcome { protocol: PROTOCOL }],
                    close: false,
                }
            }
            (FromApp::Hello { .. }, Some(_)) => Reply::error("hello déjà reçu"),
            (_, None) => Reply::error("hello attendu en premier"),
            (FromApp::Context { context }, Some(_)) => {
                conn.context = context;
                Reply::default()
            }
            (FromApp::Commands { commands }, Some(_)) => {
                conn.commands = commands;
                Reply::default()
            }
            (FromApp::Icon { id, format, data }, Some((app, _))) => {
                if !valid_icon_id(&id) {
                    return Reply::error(format!("id d'icône invalide « {id} »"));
                }
                let bytes = match base64::engine::general_purpose::STANDARD.decode(data.trim()) {
                    Ok(b) => b,
                    Err(e) => {
                        return Reply::error(format!("icône « {id} » : base64 invalide ({e})"));
                    }
                };
                if bytes.len() > MAX_ICON {
                    return Reply::error(format!("icône « {id} » : plus de {MAX_ICON} octets"));
                }
                if !format.accepts(&bytes) {
                    return Reply::error(format!(
                        "icône « {id} » : pas une image {}",
                        format.extension()
                    ));
                }
                if format == deckoder_ipc::apps::IconFormat::Png {
                    let max = deckoder_render::MAX_UNTRUSTED_SIDE;
                    match deckoder_render::raster_dimensions(&bytes) {
                        Some((w, h)) if w <= max && h <= max => {}
                        Some((w, h)) => {
                            return Reply::error(format!(
                                "icône « {id} » : {w}×{h} pixels, {max} au plus de côté"
                            ));
                        }
                        None => return Reply::error(format!("icône « {id} » : PNG illisible")),
                    }
                }
                if conn.icons.len() >= MAX_ICONS && !conn.icons.contains_key(&id) {
                    return Reply::error(format!("icône « {id} » : déjà {MAX_ICONS} icônes"));
                }
                let Some(dir) = icon_dir.map(|d| d.join(app)) else {
                    return Reply::default();
                };
                match store_icon(&dir, &id, format.extension(), &bytes) {
                    Ok((path, new)) => {
                        conn.icons.insert(id.clone(), path);
                        if new {
                            let used = self.conns.values().flat_map(|c| c.icons.values());
                            prune_icons(&dir, &id, &used.collect(), MAX_ICONS);
                        }
                    }
                    Err(e) => tracing::warn!("icône {id} de {app} : {e}"),
                }
                Reply::default()
            }
        }
    }

    /// Connected applications (hello received), oldest first.
    fn named(&self) -> impl Iterator<Item = (ConnId, &str, &Conn)> {
        self.conns
            .iter()
            .filter_map(|(id, c)| Some((*id, c.app.as_ref()?.0.as_str(), c)))
    }

    /// The connection that owns `window`: the window's process is its own, or its
    /// parent if the application starts the plugin; else an application of
    /// the same name as the window's; the latest if several.
    fn focused(&self, window: Option<&WindowInfo>) -> Option<ConnId> {
        let w = window?;
        let by_pid = self
            .named()
            .filter(|(_, _, c)| w.pid != 0 && c.window_pid == Some(w.pid))
            .map(|(id, _, _)| id)
            .last();
        by_pid.or_else(|| {
            self.named()
                .filter(|(_, name, _)| w.matches(name))
                .map(|(id, _, _)| id)
                .last()
        })
    }

    /// The focused application and its context, for the engine.
    pub fn focused_app(&self, window: Option<&WindowInfo>) -> Option<FocusedApp> {
        let id = self.focused(window)?;
        let c = &self.conns[&id];
        Some(FocusedApp::new(&c.app.as_ref()?.0, c.context.clone()))
    }

    /// Commands of each connected application: those of the focused instance,
    /// else of the latest one.
    pub fn catalogs(&self, window: Option<&WindowInfo>) -> BTreeMap<String, Vec<AppCommand>> {
        let mut out = BTreeMap::new();
        let focused = self.focused(window);
        for (id, name, c) in self.named() {
            if focused.is_none_or(|f| f == id || self.name_of(f) != Some(name)) {
                out.insert(name.to_owned(), commands_of(c));
            }
        }
        out
    }

    fn name_of(&self, id: ConnId) -> Option<&str> {
        self.conns.get(&id)?.app.as_ref().map(|(n, _)| n.as_str())
    }

    /// Where a command of `app` goes: the focused instance, else the latest.
    pub fn route(&self, app: &str, window: Option<&WindowInfo>) -> Option<ConnId> {
        self.focused(window)
            .filter(|f| self.name_of(*f) == Some(app))
            .or_else(|| {
                self.named()
                    .filter(|(_, name, _)| *name == app)
                    .map(|(id, _, _)| id)
                    .last()
            })
    }

    /// What the editor shows.
    pub fn summaries(&self, window: Option<&WindowInfo>) -> Vec<AppSummary> {
        let focused = self.focused(window);
        self.named()
            .map(|(id, name, c)| AppSummary {
                app: name.to_owned(),
                version: c.app.as_ref().and_then(|(_, v)| v.clone()),
                pid: c.pid,
                focused: focused == Some(id),
                context: c.context.clone(),
                commands: commands_of(c),
            })
            .collect()
    }
}

fn commands_of(c: &Conn) -> Vec<AppCommand> {
    c.commands
        .iter()
        .map(|w| AppCommand {
            id: w.id.clone(),
            label: w.label.clone(),
            tooltip: w.tooltip.clone(),
            icon: w
                .icon
                .as_ref()
                .and_then(|i| c.icons.get(i))
                .map(|p| p.display().to_string()),
            enabled: w.enabled,
            checked: w.checked,
        })
        .collect()
}

/// Writes an icon as `<id>-<hash>.<ext>` in `dir`: a changed image gets a new
/// name, so keys showing the old one are drawn again. Also returns whether the
/// file is a new one.
fn store_icon(dir: &Path, id: &str, ext: &str, bytes: &[u8]) -> std::io::Result<(PathBuf, bool)> {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    let path = dir.join(format!("{id}-{:016x}.{ext}", h.finish()));
    let new = !path.exists();
    if new {
        std::fs::create_dir_all(dir)?;
        let tmp = path.with_extension(format!("{ext}.tmp"));
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &path)?;
    }
    Ok((path, new))
}

/// Deletes from `dir` the previous images of the icon `id`, then the oldest
/// files past `max`; never those in `used`. The others are kept: the keys of
/// an application that left still show them.
fn prune_icons(dir: &Path, id: &str, used: &HashSet<&PathBuf>, max: usize) {
    let is_of_id = |name: &str| {
        name.strip_prefix(id)
            .and_then(|n| n.strip_prefix('-'))
            .and_then(|n| n.split_once('.'))
            .is_some_and(|(hash, _)| {
                hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())
            })
    };
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let (replaced, mut others): (Vec<_>, Vec<_>) = files
        .filter(|f| !used.contains(&f.path()))
        .partition(|f| f.file_name().to_str().is_some_and(is_of_id));
    others.sort_by_cached_key(|f| f.metadata().and_then(|m| m.modified()).ok());
    let excess = others.len().saturating_sub(max);
    for f in replaced.iter().chain(&others[..excess]) {
        if let Err(e) = std::fs::remove_file(f.path()) {
            tracing::warn!("ancienne icône {} : {e}", f.path().display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deckoder_model::ContextValue;

    /// A PNG of `w`×`h` pixels as its header says; its pixels hold one only,
    /// enough to read the header (the daemon decodes nothing).
    fn png(w: u32, h: u32) -> Vec<u8> {
        fn crc32(bytes: &[u8]) -> u32 {
            let mut c = !0u32;
            for &b in bytes {
                c ^= u32::from(b);
                for _ in 0..8 {
                    c = if c & 1 != 0 {
                        0xEDB8_8320 ^ (c >> 1)
                    } else {
                        c >> 1
                    };
                }
            }
            !c
        }
        fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
            out.extend((data.len() as u32).to_be_bytes());
            let start = out.len();
            out.extend(kind);
            out.extend(data);
            let crc = crc32(&out[start..]);
            out.extend(crc.to_be_bytes());
        }
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend(w.to_be_bytes());
        ihdr.extend(h.to_be_bytes());
        ihdr.extend([8, 6, 0, 0, 0]);
        chunk(&mut out, b"IHDR", &ihdr);
        // zlib, one stored block: filter byte and one RGBA pixel.
        let raw = [0u8, 255, 0, 0, 255];
        let (mut a, mut b) = (1u32, 0u32);
        for &x in &raw {
            a = (a + u32::from(x)) % 65521;
            b = (b + a) % 65521;
        }
        let mut idat = vec![0x78, 0x01, 0x01, 5, 0, 0xfa, 0xff];
        idat.extend(raw);
        idat.extend(((b << 16) | a).to_be_bytes());
        chunk(&mut out, b"IDAT", &idat);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    fn hello(app: &str) -> FromApp {
        FromApp::Hello {
            app: app.into(),
            protocol: PROTOCOL,
            version: None,
            child: false,
        }
    }

    fn msg(apps: &mut Apps, conn: ConnId, message: FromApp) -> Reply {
        apps.handle(AppEvent::Message { conn, message })
    }

    fn connect(apps: &mut Apps, conn: ConnId, pid: u32, app: &str) {
        apps.handle(AppEvent::Connected {
            conn,
            pid: Some(pid),
        });
        assert_eq!(
            msg(apps, conn, hello(app)).send,
            [ToApp::Welcome { protocol: PROTOCOL }]
        );
    }

    fn window(class: &str, pid: u32) -> WindowInfo {
        WindowInfo {
            class: class.into(),
            pid,
            ..Default::default()
        }
    }

    #[test]
    fn hello_comes_first_and_must_be_valid() {
        let mut apps = Apps::new(None);
        apps.handle(AppEvent::Connected { conn: 1, pid: None });
        let r = msg(
            &mut apps,
            1,
            FromApp::Context {
                context: AppContext::new(),
            },
        );
        assert!(matches!(&r.send[0], ToApp::Error { message } if message.contains("hello")));
        let r = msg(
            &mut apps,
            1,
            FromApp::Hello {
                app: "FreeCAD".into(),
                protocol: PROTOCOL,
                version: None,
                child: false,
            },
        );
        assert!(r.close, "bad name");
        let r = msg(
            &mut apps,
            1,
            FromApp::Hello {
                app: "freecad".into(),
                protocol: PROTOCOL + 1,
                version: None,
                child: false,
            },
        );
        assert!(r.close, "other protocol");
        assert!(apps.summaries(None).is_empty());
        connect(&mut apps, 2, 10, "freecad");
        assert!(msg(&mut apps, 2, hello("freecad")).send[0] != ToApp::Welcome { protocol: 1 });
    }

    /// The window's process says which connection has the focus; its name is the
    /// fallback when the process is unknown.
    #[test]
    fn the_focused_window_picks_the_application() {
        let mut apps = Apps::new(None);
        connect(&mut apps, 1, 100, "freecad");
        connect(&mut apps, 2, 200, "freecad");
        connect(&mut apps, 3, 300, "blender");
        let ctx: AppContext = [("workbench".to_string(), ContextValue::Text("A".into()))].into();
        msg(&mut apps, 1, FromApp::Context { context: ctx });

        let first = window("org.freecad.FreeCAD", 100);
        let f = apps.focused_app(Some(&first)).unwrap();
        assert_eq!(f.name, "freecad");
        assert_eq!(f.context["workbench"], ContextValue::Text("A".into()));
        assert!(apps.focused_app(Some(&window("firefox", 400))).is_none());
        // Unknown process: the latest instance of the same name.
        let f = apps
            .focused_app(Some(&window("org.freecad.FreeCAD", 0)))
            .unwrap();
        assert!(!f.context.contains_key("workbench"), "instance 2");

        assert_eq!(apps.route("freecad", Some(&first)), Some(1));
        assert_eq!(apps.route("freecad", Some(&window("firefox", 1))), Some(2));
        assert_eq!(apps.route("blender", Some(&first)), Some(3));
        assert_eq!(apps.route("kicad", Some(&first)), None);

        let s = apps.summaries(Some(&first));
        assert_eq!(s.len(), 3);
        assert!(s[0].focused && !s[1].focused);
        apps.handle(AppEvent::Disconnected { conn: 1 });
        assert_eq!(apps.route("freecad", Some(&first)), Some(2));
    }

    /// Firefox and Thunderbird start their plugin's program: the window is its
    /// parent's, whatever its class (`firefox-esr`, `firefox-developer-edition`…).
    #[test]
    fn a_plugin_started_by_its_application_has_the_window_of_its_parent() {
        let connect_child = |apps: &mut Apps, conn, pid, app: &str| {
            apps.handle(AppEvent::Connected {
                conn,
                pid: Some(pid),
            });
            let hello = FromApp::Hello {
                app: app.into(),
                protocol: PROTOCOL,
                version: None,
                child: true,
            };
            assert_eq!(
                msg(apps, conn, hello).send,
                [ToApp::Welcome { protocol: PROTOCOL }]
            );
        };
        let name = |apps: &Apps, class: &str, pid| {
            apps.focused_app(Some(&window(class, pid))).map(|a| a.name)
        };
        // This process stands for the application; the program ends with its input.
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let (program, application) = (child.id(), std::process::id());

        for app in ["firefox", "thunderbird"] {
            let mut apps = Apps::new(None);
            connect_child(&mut apps, 1, program, app);
            for class in ["firefox-esr", "firefox-developer-edition", "betterbird"] {
                assert_eq!(name(&apps, class, application).as_deref(), Some(app));
                // Another process: no other application is taken for it.
                assert_eq!(name(&apps, class, application + 1), None);
            }
            assert_eq!(name(&apps, "org.kde.konsole", 0), None);
        }

        // Two profiles: each window has its own, not the latest.
        let mut apps = Apps::new(None);
        connect_child(&mut apps, 1, program, "firefox");
        connect(&mut apps, 2, u32::MAX, "firefox");
        let window = window("firefox", application);
        assert_eq!(apps.route("firefox", Some(&window)), Some(1));

        // An application is not taken for the terminal that started it.
        let mut apps = Apps::new(None);
        connect(&mut apps, 1, program, "freecad");
        assert_eq!(name(&apps, "org.kde.konsole", application), None);
        assert_eq!(name(&apps, "freecad", program).as_deref(), Some("freecad"));

        // The program is gone already: by name, as before.
        let mut apps = Apps::new(None);
        connect_child(&mut apps, 1, u32::MAX, "firefox");
        assert_eq!(name(&apps, "firefox", 400).as_deref(), Some("firefox"));
        assert_eq!(name(&apps, "firefox-esr", 400), None);

        drop(child.stdin.take());
        child.wait().unwrap();
    }

    /// The Python bridge plugins use speaks the protocol of the daemon: it says
    /// hello, sends its icon, commands and context, and runs a command.
    #[test]
    fn the_python_bridge_talks_to_the_daemon() {
        use deckoder_ipc::apps::AppServer;
        use std::process::{Command, Stdio};
        use std::sync::mpsc::channel;
        use std::time::Duration;

        if Command::new("python3").arg("--version").output().is_err() {
            eprintln!("python3 absent : test sauté");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        // A runtime directory: closed to others, as the daemon requires.
        std::fs::set_permissions(
            tmp.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let socket = tmp.path().join("run/apps/apps.sock");
        let (tx, rx) = channel();
        let lock =
            deckoder_ipc::InstanceLock::acquire(&tmp.path().join("run/deckoderd.sock")).unwrap();
        let server = AppServer::start(&socket, &lock, tx, |e| e).unwrap();
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bridges/python/deckoder_bridge.py");
        let mut child = Command::new("python3")
            .arg("-I")
            .arg(&script)
            .arg("selftest")
            .env("DECKODER_APPS_SOCKET", &socket)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();

        let mut apps = Apps::new(Some(tmp.path().join("icons")));
        let mut invoked = false;
        let mut reported = None;
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            let Ok(ev) = rx.recv_timeout(Duration::from_millis(200)) else {
                continue;
            };
            let conn = match &ev {
                AppEvent::Connected { conn, .. }
                | AppEvent::Message { conn, .. }
                | AppEvent::Invalid { conn, .. }
                | AppEvent::Disconnected { conn } => *conn,
            };
            let gone = matches!(ev, AppEvent::Disconnected { .. });
            if let AppEvent::Message {
                message: FromApp::Context { context },
                ..
            } = &ev
                && context.contains_key("invoked")
            {
                reported = Some(context["invoked"].clone());
            }
            let reply = apps.handle(ev);
            assert!(
                !reply.send.iter().any(|m| matches!(m, ToApp::Error { .. })),
                "{reply:?}"
            );
            for m in &reply.send {
                server.send(conn, m);
            }
            let catalog = apps.catalogs(None);
            if !invoked
                && let Some(commands) = catalog.get("demo")
                && commands
                    .iter()
                    .any(|c| c.id == "demo.hello" && c.icon.is_some())
            {
                let target = apps.route("demo", None).unwrap();
                assert!(server.send(
                    target,
                    &ToApp::Invoke {
                        command: "demo.hello".into(),
                        args: AppContext::new(),
                    }
                ));
                invoked = true;
            }
            if gone {
                break;
            }
        }
        let status = child.wait().unwrap();
        assert!(status.success(), "selftest : {status}");
        assert_eq!(reported, Some(ContextValue::Text("demo.hello".into())));
    }

    /// A changed icon replaces its file, unless another instance of the
    /// application still shows the old one; what a previous run left goes too.
    #[test]
    fn replaced_icons_leave_no_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("freecad");
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("etat-0123456789abcdef.png");
        let others = ["etat-2-0123456789abcdef.svg", "etat-final.png"].map(|f| dir.join(f));
        for f in others.iter().chain([&old]) {
            std::fs::write(f, "x").unwrap();
        }
        let mut apps = Apps::new(Some(tmp.path().to_path_buf()));
        connect(&mut apps, 1, 100, "freecad");
        connect(&mut apps, 2, 200, "freecad");
        let send = |apps: &mut Apps, conn, side| {
            let r = msg(
                apps,
                conn,
                FromApp::Icon {
                    id: "etat".into(),
                    format: deckoder_ipc::apps::IconFormat::Png,
                    data: base64::engine::general_purpose::STANDARD.encode(png(side, 1)),
                },
            );
            assert!(r.send.is_empty());
            apps.conns[&conn].icons["etat"].clone()
        };
        let first = send(&mut apps, 1, 1);
        assert_eq!(send(&mut apps, 2, 1), first);
        assert!(!old.exists() && others.iter().all(|f| f.exists()));
        let second = send(&mut apps, 1, 2);
        assert!(first.exists() && second.exists(), "2 still shows the first");
        let third = send(&mut apps, 2, 3);
        assert!(!first.exists() && second.exists() && third.exists());
    }

    /// Icons under ever new ids: the oldest files go, never those in use.
    #[test]
    fn the_oldest_icons_go_past_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let files: Vec<PathBuf> = (0..6u32)
            .map(|i| {
                let (path, new) =
                    store_icon(tmp.path(), &format!("i{i}"), "png", &png(1, 1)).unwrap();
                assert!(new);
                let at = std::time::SystemTime::UNIX_EPOCH
                    + std::time::Duration::from_secs(u64::from(i));
                let f = std::fs::File::options().write(true).open(&path).unwrap();
                f.set_modified(at).unwrap();
                path
            })
            .collect();
        prune_icons(tmp.path(), "autre", &HashSet::from([&files[0]]), 3);
        let left: Vec<bool> = files.iter().map(|f| f.exists()).collect();
        assert_eq!(left, [true, false, false, true, true, true]);
    }

    #[test]
    fn icons_are_checked_stored_and_given_to_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let mut apps = Apps::new(Some(tmp.path().to_path_buf()));
        connect(&mut apps, 1, 100, "freecad");
        msg(
            &mut apps,
            1,
            FromApp::Commands {
                commands: vec![WireCommand {
                    id: "Std_New".into(),
                    label: "Nouveau".into(),
                    tooltip: String::new(),
                    icon: Some("new".into()),
                    enabled: true,
                    checked: None,
                }],
            },
        );
        let icon = |apps: &Apps| apps.catalogs(None)["freecad"][0].icon.clone();
        assert_eq!(icon(&apps), None, "not sent yet");

        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        for (id, format, data, why) in [
            (
                "../x",
                deckoder_ipc::apps::IconFormat::Png,
                b64(&png(1, 1)),
                "id",
            ),
            (
                "new",
                deckoder_ipc::apps::IconFormat::Png,
                "%%".into(),
                "base64",
            ),
            (
                "new",
                deckoder_ipc::apps::IconFormat::Png,
                b64(b"<svg/>"),
                "format",
            ),
            (
                "new",
                deckoder_ipc::apps::IconFormat::Png,
                b64(&png(11000, 11000)),
                "dimensions",
            ),
            (
                "new",
                deckoder_ipc::apps::IconFormat::Png,
                b64(b"\x89PNG\r\n\x1a\nfake"),
                "header",
            ),
        ] {
            let r = msg(
                &mut apps,
                1,
                FromApp::Icon {
                    id: id.into(),
                    format,
                    data,
                },
            );
            assert!(matches!(r.send.as_slice(), [ToApp::Error { .. }]), "{why}");
        }
        let r = msg(
            &mut apps,
            1,
            FromApp::Icon {
                id: "new".into(),
                format: deckoder_ipc::apps::IconFormat::Png,
                data: b64(&png(1, 1)),
            },
        );
        assert!(r.send.is_empty());
        let path = PathBuf::from(icon(&apps).unwrap());
        assert!(path.starts_with(tmp.path().join("freecad")));
        assert_eq!(std::fs::read(&path).unwrap(), png(1, 1));
    }
}
