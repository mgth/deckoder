//! Protocol between `deckoderd` and the applications' plugins (FreeCAD, Blender…).
//!
//! One JSON object per line over `$XDG_RUNTIME_DIR/deckoder/apps/apps.sock`,
//! reachable by the user only. A plugin starts with [`FromApp::Hello`], then sends its
//! context and its commands whenever they change, each time in full. The daemon
//! answers with [`ToApp::Welcome`] and sends [`ToApp::Invoke`] when a key runs one
//! of its commands. See `docs/apps.md`.
//!
//! The daemon learns the plugin's process from the socket itself (`SO_PEERCRED`):
//! that is how it knows which window belongs to which connection. A plugin that
//! runs in a program its application starts says so ([`FromApp::Hello::child`]):
//! the window is then its parent's.

use std::io::{BufRead, BufReader, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use deckoder_model::AppContext;
use serde::{Deserialize, Serialize};

use crate::{BindError, InstanceLock, prepare_dir, send};

/// Version of the protocol; a plugin speaking another one is turned away.
pub const PROTOCOL: u32 = 1;
/// Longest line a plugin may send: an icon travels in one.
pub const MAX_LINE: usize = 4 << 20;
/// Largest icon, once decoded.
pub const MAX_ICON: usize = 1 << 20;

/// Socket path: `$XDG_RUNTIME_DIR/deckoder/apps/apps.sock`. Its own directory,
/// below the editor's: a sandboxed application (Flatpak) given this one
/// reaches the plugins' socket, not the editor's nor the instance lock.
pub fn socket_path() -> PathBuf {
    crate::socket_path()
        .with_file_name("apps")
        .join("apps.sock")
}

/// What a plugin sends.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromApp {
    /// First message: who is speaking.
    Hello {
        /// Short lowercase name, the one profiles use: `freecad`.
        app: String,
        protocol: u32,
        /// The application's version, for the logs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
        /// The plugin is a program that the application itself starts (native
        /// messaging): the window belongs to its parent process. Only the
        /// plugin knows: the parent of an application is any program that
        /// started it, a terminal for instance.
        #[serde(
            default,
            deserialize_with = "null_as_default",
            skip_serializing_if = "std::ops::Not::not"
        )]
        child: bool,
    },
    /// What the user is doing now, in full: replaces the previous context. A
    /// `null` entry, or list item, counts as absent (Python's `None`).
    Context {
        #[serde(deserialize_with = "context_without_nulls")]
        context: AppContext,
    },
    /// The commands worth showing now, in full.
    Commands { commands: Vec<WireCommand> },
    /// An image commands refer to by `id`.
    Icon {
        id: String,
        format: IconFormat,
        /// The file's bytes, in base64.
        data: String,
    },
}

/// A command as a plugin describes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WireCommand {
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub label: String,
    #[serde(
        default,
        deserialize_with = "null_as_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub tooltip: String,
    /// Id of an image sent with [`FromApp::Icon`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default = "yes", deserialize_with = "null_as_yes")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
}

fn yes() -> bool {
    true
}

// A plugin in Python writes `None` for « nothing »: `null` means absent, as if
// the field were left out, rather than refusing the whole message.

fn null_as_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

fn null_as_yes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(d)?.unwrap_or(true))
}

fn context_without_nulls<'de, D: serde::Deserializer<'de>>(d: D) -> Result<AppContext, D::Error> {
    fn strip(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(map) => {
                map.retain(|_, v| !v.is_null());
                map.values_mut().for_each(strip);
            }
            serde_json::Value::Array(items) => {
                items.retain(|v| !v.is_null());
                items.iter_mut().for_each(strip);
            }
            _ => {}
        }
    }
    let mut v = serde_json::Value::deserialize(d)?;
    strip(&mut v);
    serde_json::from_value(v).map_err(serde::de::Error::custom)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IconFormat {
    Png,
    Svg,
}

impl IconFormat {
    pub fn extension(self) -> &'static str {
        match self {
            IconFormat::Png => "png",
            IconFormat::Svg => "svg",
        }
    }

    /// Whether `bytes` look like an image of this format.
    pub fn accepts(self, bytes: &[u8]) -> bool {
        match self {
            IconFormat::Png => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            IconFormat::Svg => {
                // Anywhere in the file: a licence comment, a DOCTYPE or
                // metadata may come before the root. The renderer checks the
                // rest.
                bytes.windows(4).any(|w| w == b"<svg")
            }
        }
    }
}

/// What the daemon sends.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToApp {
    /// The hello was accepted.
    Welcome { protocol: u32 },
    /// Run a command.
    Invoke {
        command: String,
        #[serde(default, skip_serializing_if = "AppContext::is_empty")]
        args: AppContext,
    },
    /// Something the plugin sent was refused; the connection stays open unless
    /// the hello was.
    Error { message: String },
}

/// Whether `id` can name a file in the icon cache: letters, digits, `-`, `_`, `.`
/// not leading, 1 to 64 of them.
pub fn valid_icon_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Whether `name` is a usable application name: lowercase letters, digits, `-`,
/// `_`, 1 to 32 of them.
pub fn valid_app_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

// ---------------------------------------------------------------- daemon side

pub type ConnId = u64;

/// What the plugins' server reports to the daemon's main loop.
#[derive(Debug)]
pub enum AppEvent {
    /// A plugin connected; `pid` is its process, as the kernel tells it.
    Connected {
        conn: ConnId,
        pid: Option<u32>,
    },
    Message {
        conn: ConnId,
        message: FromApp,
    },
    /// A line that is not a message: reported to the plugin, then ignored.
    Invalid {
        conn: ConnId,
        error: String,
    },
    Disconnected {
        conn: ConnId,
    },
}

/// Listening socket for the plugins, plus their write halves.
pub struct AppServer {
    path: PathBuf,
    conns: Arc<Mutex<Vec<(ConnId, UnixStream)>>>,
}

impl AppServer {
    /// Binds the socket and accepts plugins; events go to `events`, wrapped by
    /// `wrap`. `lock`, the daemon's, is taken for a socket of the same private
    /// directory: a socket left there is stale and replaced.
    pub fn start<E: Send + 'static>(
        path: &Path,
        lock: &InstanceLock,
        events: Sender<E>,
        wrap: fn(AppEvent) -> E,
    ) -> Result<AppServer, BindError> {
        let dir = prepare_dir(path).map_err(BindError::Io)?;
        assert_eq!(
            dir.parent(),
            Some(lock.dir.as_path()),
            "lock taken for another directory"
        );
        if UnixStream::connect(path).is_ok() {
            return Err(BindError::AlreadyRunning(path.into()));
        }
        match std::fs::remove_file(path) {
            Ok(()) => tracing::info!("socket périmé remplacé : {}", path.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(BindError::Io(e)),
        }
        let listener = UnixListener::bind(path).map_err(BindError::Io)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(BindError::Io)?;

        let conns: Arc<Mutex<Vec<(ConnId, UnixStream)>>> = Arc::default();
        let next_id = Arc::new(AtomicU64::new(1));
        let registry = conns.clone();
        std::thread::Builder::new()
            .name("deckoder-apps".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { continue };
                    let conn = next_id.fetch_add(1, Ordering::Relaxed);
                    let Ok(writer) = stream.try_clone() else {
                        continue;
                    };
                    let _ = writer.set_write_timeout(Some(Duration::from_millis(500)));
                    let pid = peer_pid(&stream);
                    registry.lock().unwrap().push((conn, writer));
                    if events
                        .send(wrap(AppEvent::Connected { conn, pid }))
                        .is_err()
                    {
                        return;
                    }
                    let events = events.clone();
                    let registry = registry.clone();
                    std::thread::spawn(move || {
                        let mut reader = BufReader::new(stream);
                        loop {
                            let event = match read_line(&mut reader) {
                                Ok(None) | Err(_) => break,
                                Ok(Some(line)) if line.trim().is_empty() => continue,
                                Ok(Some(line)) => match serde_json::from_str::<FromApp>(&line) {
                                    Ok(message) => AppEvent::Message { conn, message },
                                    Err(e) => AppEvent::Invalid {
                                        conn,
                                        error: e.to_string(),
                                    },
                                },
                            };
                            if events.send(wrap(event)).is_err() {
                                break;
                            }
                        }
                        registry.lock().unwrap().retain(|(c, _)| *c != conn);
                        let _ = events.send(wrap(AppEvent::Disconnected { conn }));
                    });
                }
            })
            .map_err(BindError::Io)?;
        Ok(AppServer {
            path: path.into(),
            conns,
        })
    }

    /// Sends `msg` to one plugin; false if it is gone or stopped reading.
    pub fn send(&self, conn: ConnId, msg: &ToApp) -> bool {
        let mut conns = self.conns.lock().unwrap();
        let Some(i) = conns.iter().position(|(c, _)| *c == conn) else {
            return false;
        };
        if send(&mut conns[i].1, msg).is_ok() {
            return true;
        }
        let (_, s) = conns.remove(i);
        let _ = s.shutdown(std::net::Shutdown::Both);
        false
    }

    /// Closes a plugin's connection.
    pub fn close(&self, conn: ConnId) {
        let mut conns = self.conns.lock().unwrap();
        if let Some(i) = conns.iter().position(|(c, _)| *c == conn) {
            let (_, s) = conns.remove(i);
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl Drop for AppServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// One line, without its end; `None` at the end of the stream. A line longer than
/// [`MAX_LINE`] ends the connection.
fn read_line(reader: &mut impl BufRead) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    let n = reader
        .by_ref()
        .take(MAX_LINE as u64 + 1)
        .read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() != Some(&b'\n') && buf.len() > MAX_LINE {
        return Err(std::io::Error::other("ligne trop longue"));
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(std::io::Error::other)
}

/// Process at the other end of the socket.
fn peer_pid(stream: &UnixStream) -> Option<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes of the sizes given, and the
    // descriptor stays open while `stream` is borrowed.
    let r = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    (r == 0 && cred.pid > 0).then_some(cred.pid as u32)
}

/// Process that started `pid`, unless it ended since: the kernel then gives
/// another one, the session's.
pub fn parent_pid(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let parent = status.lines().find_map(|l| l.strip_prefix("PPid:"))?;
    parent.trim().parse().ok().filter(|p| *p > 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::mpsc::channel;

    #[test]
    fn messages_read_as_documented() {
        let m: FromApp = serde_json::from_str(
            r#"{"type":"hello","app":"freecad","protocol":1,"version":"1.1"}"#,
        )
        .unwrap();
        assert_eq!(
            m,
            FromApp::Hello {
                app: "freecad".into(),
                protocol: 1,
                version: Some("1.1".into()),
                child: false,
            }
        );
        let m: FromApp =
            serde_json::from_str(r#"{"type":"hello","app":"firefox","protocol":1,"child":true}"#)
                .unwrap();
        assert!(matches!(m, FromApp::Hello { child: true, .. }));
        let m: FromApp = serde_json::from_str(
            r#"{"type":"context","context":{"workbench":"SketcherWorkbench","selection":["Edge"],"dof":3}}"#,
        )
        .unwrap();
        let FromApp::Context { context } = m else {
            panic!()
        };
        assert_eq!(context["dof"], deckoder_model::ContextValue::Int(3));
        // `None` from Python: absent, the rest of the message kept.
        let m: FromApp = serde_json::from_str(
            r#"{"type":"context","context":{"workbench":"PartDesign","edit":null,"selection":["Edge",null]}}"#,
        )
        .unwrap();
        let FromApp::Context { context } = m else {
            panic!()
        };
        assert!(!context.contains_key("edit"));
        assert_eq!(
            context["selection"],
            deckoder_model::ContextValue::List(vec![deckoder_model::ContextValue::Text(
                "Edge".into()
            )])
        );
        let m: FromApp = serde_json::from_str(
            r#"{"type":"commands","commands":[{"id":"X","label":null,"tooltip":null,"icon":null,"enabled":null,"checked":null}]}"#,
        )
        .unwrap();
        let FromApp::Commands { commands } = m else {
            panic!()
        };
        assert_eq!(
            commands,
            [WireCommand {
                id: "X".into(),
                label: String::new(),
                tooltip: String::new(),
                icon: None,
                enabled: true,
                checked: None,
            }]
        );
        let m: FromApp = serde_json::from_str(
            r#"{"type":"commands","commands":[{"id":"Std_New","label":"Nouveau"},{"id":"X","enabled":false,"checked":true}]}"#,
        )
        .unwrap();
        let FromApp::Commands { commands } = m else {
            panic!()
        };
        assert!(commands[0].enabled, "enabled unless said otherwise");
        assert_eq!(commands[1].checked, Some(true));
        assert_eq!(
            serde_json::to_string(&ToApp::Invoke {
                command: "Std_New".into(),
                args: AppContext::new()
            })
            .unwrap(),
            r#"{"type":"invoke","command":"Std_New"}"#
        );
    }

    #[test]
    fn names_and_icons_are_checked() {
        assert!(valid_app_name("freecad"));
        assert!(!valid_app_name("FreeCAD"));
        assert!(!valid_app_name("../x"));
        assert!(!valid_app_name(""));
        assert!(valid_icon_id("Sketcher_CreateLine.v2"));
        assert!(!valid_icon_id("../etc"));
        assert!(!valid_icon_id(".hidden"));
        assert!(!valid_icon_id(&"a".repeat(65)));
        assert!(IconFormat::Png.accepts(b"\x89PNG\r\n\x1a\nrest"));
        assert!(!IconFormat::Png.accepts(b"<svg/>"));
        assert!(IconFormat::Svg.accepts(b"<?xml version='1.0'?>\n<svg xmlns=''/>"));
        assert!(!IconFormat::Svg.accepts(b"\x89PNG"));
        let long_header = format!(
            "<?xml version=\"1.0\"?>\n<!--{}-->\n<svg/>",
            "x".repeat(4000)
        );
        assert!(IconFormat::Svg.accepts(long_header.as_bytes()));
    }

    #[test]
    fn plugins_connect_talk_and_leave() {
        // A runtime directory: closed to others, as the daemon requires.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = tmp.path().join("d/apps/apps.sock");
        let (tx, rx) = channel();
        let lock = InstanceLock::acquire(&tmp.path().join("d/deckoderd.sock")).unwrap();
        let server = AppServer::start(&path, &lock, tx, |e| e).unwrap();
        let next = || rx.recv_timeout(Duration::from_secs(3)).unwrap();

        let mut plugin = UnixStream::connect(&path).unwrap();
        let AppEvent::Connected { conn, pid } = next() else {
            panic!()
        };
        assert_eq!(pid, Some(std::process::id()), "same process here");
        plugin
            .write_all(b"{\"type\":\"hello\",\"app\":\"demo\",\"protocol\":1}\n\nnot json\n")
            .unwrap();
        assert!(matches!(
            next(),
            AppEvent::Message {
                message: FromApp::Hello { .. },
                ..
            }
        ));
        assert!(
            matches!(next(), AppEvent::Invalid { .. }),
            "blank line skipped"
        );

        assert!(server.send(
            conn,
            &ToApp::Invoke {
                command: "go".into(),
                args: AppContext::new()
            }
        ));
        let mut line = String::new();
        BufReader::new(plugin.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "{\"type\":\"invoke\",\"command\":\"go\"}\n");

        drop(plugin);
        assert!(matches!(next(), AppEvent::Disconnected { conn: c } if c == conn));
        assert!(!server.send(conn, &ToApp::Welcome { protocol: 1 }));
    }

    #[test]
    fn an_endless_line_ends_the_connection() {
        let mut data = vec![b'x'; MAX_LINE + 10];
        data.push(b'\n');
        let mut r = BufReader::new(data.as_slice());
        assert!(read_line(&mut r).is_err());
        let mut ok = BufReader::new(&b"abc\ndef"[..]);
        assert_eq!(read_line(&mut ok).unwrap().as_deref(), Some("abc"));
        assert_eq!(read_line(&mut ok).unwrap().as_deref(), Some("def"));
        assert_eq!(read_line(&mut ok).unwrap(), None);
    }
}
