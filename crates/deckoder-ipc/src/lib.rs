//! Protocol between `deckoderd` and its clients (the editor).
//!
//! One JSON object per line over a Unix socket in `$XDG_RUNTIME_DIR/deckoder/`, a
//! directory only the user can enter. Clients send [`Request`]s; the daemon sends
//! [`Notice`]s to every client whenever its state changes, and its full state when a
//! client connects.
//!
//! The profile itself does not travel here: both sides read the same files, and the
//! daemon reloads them when the editor saves.
//!
//! Applications' plugins have their own socket and protocol: see [`apps`].

pub mod apps;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use deckoder_model::{AppCommand, AppContext, LayerOp, Pos};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Press the key at `pos`, as if on the device: its action runs in the daemon.
    Press { pos: Pos },
    /// Release the key at `pos` (scripts get `release`).
    Release { pos: Pos },
    /// Change a layer's visibility on the device.
    Layer { op: LayerOp, layer: String },
    /// Download the icon of the site of `url` again.
    RefreshFavicon { url: String },
    /// A secret of the keyring changed: read them again.
    SecretsChanged,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Notice {
    /// Layer stack of the daemon: order from bottom to top, and the visible layers.
    Stack {
        order: Vec<String>,
        visible: Vec<String>,
    },
    /// Device status.
    Device {
        connected: bool,
        model: Option<String>,
    },
    /// The daemon loaded the profile (`ok`) or kept the previous one (`!ok`).
    Profile { ok: bool, message: String },
    /// Applications connected through their plugin.
    Apps { apps: Vec<AppSummary> },
}

/// An application connected through its plugin, as the editor shows it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AppSummary {
    pub app: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Its window has the focus.
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub context: AppContext,
    #[serde(default)]
    pub commands: Vec<AppCommand>,
}

/// Socket path: `$XDG_RUNTIME_DIR/deckoder/deckoderd.sock`.
pub fn socket_path() -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join(format!("deckoder-{}", uid())));
    runtime.join("deckoder").join("deckoderd.sock")
}

fn uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(0)
}

/// Writes one message as a JSON line.
pub fn send<T: Serialize>(stream: &mut impl Write, msg: &T) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line)
}

// ---------------------------------------------------------------- daemon side

pub type ClientId = u64;

/// What the server thread reports to the daemon's main loop.
#[derive(Debug)]
pub enum ServerEvent {
    Connected(ClientId),
    Request(ClientId, Request),
}

/// Listening socket plus the connected clients' write halves.
pub struct Server {
    path: PathBuf,
    clients: Arc<Mutex<Vec<(ClientId, UnixStream)>>>,
}

#[derive(Debug)]
pub enum BindError {
    /// Another daemon answers on the socket.
    AlreadyRunning(PathBuf),
    Io(std::io::Error),
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BindError::AlreadyRunning(p) => {
                write!(f, "un autre deckoderd répond déjà sur {}", p.display())
            }
            BindError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for BindError {}

impl Server {
    /// Binds the socket and starts accepting clients; events go to `events`, wrapped
    /// by `wrap` so they fit the daemon's own event type.
    pub fn start<E: Send + 'static>(
        path: &Path,
        events: Sender<E>,
        wrap: fn(ServerEvent) -> E,
    ) -> Result<Server, BindError> {
        if UnixStream::connect(path).is_ok() {
            return Err(BindError::AlreadyRunning(path.into()));
        }
        let dir = path.parent().expect("socket path has a parent");
        std::fs::create_dir_all(dir).map_err(BindError::Io)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(BindError::Io)?;
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path).map_err(BindError::Io)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(BindError::Io)?;

        let clients: Arc<Mutex<Vec<(ClientId, UnixStream)>>> = Arc::default();
        let next_id = Arc::new(AtomicU64::new(1));
        let registry = clients.clone();
        std::thread::Builder::new()
            .name("deckoder-ipc".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { continue };
                    let id = next_id.fetch_add(1, Ordering::Relaxed);
                    let Ok(writer) = stream.try_clone() else {
                        continue;
                    };
                    let _ = writer.set_write_timeout(Some(Duration::from_millis(500)));
                    registry.lock().unwrap().push((id, writer));
                    if events.send(wrap(ServerEvent::Connected(id))).is_err() {
                        return;
                    }
                    let events = events.clone();
                    let registry = registry.clone();
                    std::thread::spawn(move || {
                        for line in BufReader::new(stream).lines() {
                            let Ok(line) = line else { break };
                            match serde_json::from_str::<Request>(&line) {
                                Ok(req) => {
                                    if events.send(wrap(ServerEvent::Request(id, req))).is_err() {
                                        break;
                                    }
                                }
                                Err(e) => tracing::warn!("requête IPC invalide : {e}"),
                            }
                        }
                        registry.lock().unwrap().retain(|(c, _)| *c != id);
                    });
                }
            })
            .map_err(BindError::Io)?;
        Ok(Server {
            path: path.into(),
            clients,
        })
    }

    /// Sends `notice` to every client, dropping those that stopped reading.
    pub fn broadcast(&self, notice: &Notice) {
        self.clients
            .lock()
            .unwrap()
            .retain_mut(|(_, s)| send(s, notice).is_ok());
    }

    /// Sends `notice` to one client.
    pub fn send_to(&self, id: ClientId, notice: &Notice) {
        let mut clients = self.clients.lock().unwrap();
        if let Some(i) = clients.iter().position(|(c, _)| *c == id)
            && send(&mut clients[i].1, notice).is_err()
        {
            clients.remove(i);
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

// ---------------------------------------------------------------- client side

/// A connection to the daemon that reconnects by itself.
///
/// Notices go to the callback, called from a background thread; requests sent while
/// disconnected are dropped (and reported as such).
pub struct Client {
    writer: Arc<Mutex<Option<UnixStream>>>,
}

impl Client {
    /// `on_notice` receives `None` when the connection drops.
    pub fn start(path: PathBuf, on_notice: impl Fn(Option<Notice>) + Send + 'static) -> Client {
        let writer: Arc<Mutex<Option<UnixStream>>> = Arc::default();
        let slot = writer.clone();
        std::thread::Builder::new()
            .name("deckoder-ipc-client".into())
            .spawn(move || {
                loop {
                    if let Ok(stream) = UnixStream::connect(&path)
                        && let Ok(w) = stream.try_clone()
                    {
                        *slot.lock().unwrap() = Some(w);
                        for line in BufReader::new(stream).lines() {
                            let Ok(line) = line else { break };
                            match serde_json::from_str::<Notice>(&line) {
                                Ok(n) => on_notice(Some(n)),
                                Err(e) => tracing::warn!("message du démon invalide : {e}"),
                            }
                        }
                        *slot.lock().unwrap() = None;
                        on_notice(None);
                    }
                    std::thread::sleep(Duration::from_secs(2));
                }
            })
            .expect("spawn ipc client thread");
        Client { writer }
    }

    pub fn is_connected(&self) -> bool {
        self.writer.lock().unwrap().is_some()
    }

    /// Sends a request; false if the daemon is not connected.
    pub fn send(&self, req: &Request) -> bool {
        let mut w = self.writer.lock().unwrap();
        match w.as_mut() {
            Some(s) => send(s, req).is_ok(),
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn wire_format_is_readable() {
        let r = Request::Press {
            pos: "4,2".parse().unwrap(),
        };
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"type":"press","pos":"4,2"}"#
        );
        let n: Notice =
            serde_json::from_str(r#"{"type":"device","connected":true,"model":"Xl"}"#).unwrap();
        assert_eq!(
            n,
            Notice::Device {
                connected: true,
                model: Some("Xl".into())
            }
        );
    }

    #[test]
    fn server_and_client_talk() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("d/s.sock");
        let (tx, rx) = channel();
        let server = Server::start(&path, tx, |e| e).unwrap();
        assert!(matches!(
            Server::start(&path, channel().0, |e: ServerEvent| e),
            Err(BindError::AlreadyRunning(_))
        ));

        let (ntx, nrx) = channel();
        let client = Client::start(path.clone(), move |n| {
            let _ = ntx.send(n);
        });
        while !client.is_connected() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(client.send(&Request::Layer {
            op: LayerOp::Show,
            layer: "Dev".into()
        }));
        // The AlreadyRunning probe above connected too: the client is the last one.
        let mut last = None;
        loop {
            match rx.recv_timeout(Duration::from_secs(3)).unwrap() {
                ServerEvent::Connected(c) => last = Some(c),
                ServerEvent::Request(c, Request::Layer { layer, .. }) => {
                    assert_eq!((Some(c), layer.as_str()), (last, "Dev"));
                    break;
                }
                other => panic!("{other:?}"),
            }
        }
        let notice = Notice::Stack {
            order: vec!["Main".into()],
            visible: vec!["Main".into()],
        };
        server.broadcast(&notice);
        assert_eq!(
            nrx.recv_timeout(Duration::from_secs(3)).unwrap(),
            Some(notice)
        );
        let mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}
