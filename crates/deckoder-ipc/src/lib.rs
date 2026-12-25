//! Protocol between `deckoderd` and its clients (the editor).
//!
//! One JSON object per line over a Unix socket in `$XDG_RUNTIME_DIR/deckoder/`, a
//! directory only the user can enter: both sides check it, and refuse to listen or
//! to connect elsewhere. Clients send [`Request`]s; the daemon sends
//! [`Notice`]s to every client whenever its state changes, and its full state when a
//! client connects.
//!
//! The profile itself does not travel here: both sides read the same files, and the
//! daemon reloads them when the editor saves.
//!
//! Applications' plugins have their own socket and protocol: see [`apps`].

pub mod apps;

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use deckoder_model::runtime::{check_private_dir, make_private_dir, runtime_dir_path};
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

/// Socket path: `$XDG_RUNTIME_DIR/deckoder/deckoderd.sock`. Without
/// `XDG_RUNTIME_DIR`, the session's usual one, `/run/user/<uid>`, which only the
/// system creates: never a shared directory such as `/tmp`. The server and the
/// clients check that the directory is private before using it.
pub fn socket_path() -> PathBuf {
    runtime_dir_path()
        .unwrap_or_else(|| {
            use std::os::unix::fs::MetadataExt;
            let uid = std::fs::metadata("/proc/self").map_or(0, |m| m.uid());
            Path::new("/run/user")
                .join(uid.to_string())
                .join("deckoder")
        })
        .join("deckoderd.sock")
}

/// Creates the socket's directory if needed, closed to others, and checks that
/// it and its parent (the runtime directory) belong to the user alone.
fn prepare_dir(socket: &Path) -> std::io::Result<&Path> {
    let dir = socket.parent().expect("socket path has a parent");
    if let Some(base) = dir.parent() {
        check_private_dir(base)?;
    }
    make_private_dir(dir)?;
    Ok(dir)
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
    /// The client closed its connection, or it broke: what it started (keys
    /// held down) is to be called off.
    Disconnected(ClientId),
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
    /// Another daemon holds the instance lock.
    Locked(PathBuf),
    Io(std::io::Error),
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BindError::AlreadyRunning(p) => {
                write!(f, "un autre deckoderd répond déjà sur {}", p.display())
            }
            BindError::Locked(p) => {
                write!(f, "un autre deckoderd tourne déjà (verrou {})", p.display())
            }
            BindError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for BindError {}

/// The right to be the daemon: an exclusive lock on `deckoderd.lock`, beside the
/// socket, held until dropped (or until the process ends, however it ends).
///
/// Taken before anything else happens, so that a second daemon stops before
/// running the profile's scripts, and required to replace a stale socket.
pub struct InstanceLock {
    _file: File,
    dir: PathBuf,
}

impl InstanceLock {
    /// Takes the lock of the daemon listening on `socket`; fails at once if
    /// another process has it, or if a daemon answers on the socket without it
    /// (one started before the lock existed, still running across an upgrade).
    pub fn acquire(socket: &Path) -> Result<InstanceLock, BindError> {
        let dir = prepare_dir(socket).map_err(BindError::Io)?;
        let path = dir.join("deckoderd.lock");
        // The file stays: removing it would let two daemons lock two files.
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(BindError::Io)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(BindError::Locked(path)),
            Err(TryLockError::Error(e)) => return Err(BindError::Io(e)),
        }
        // Under the lock, so that no daemon can start listening meanwhile.
        if UnixStream::connect(socket).is_ok() {
            return Err(BindError::AlreadyRunning(socket.into()));
        }
        // For a person looking: which process holds it.
        let _ = file
            .set_len(0)
            .and_then(|()| writeln!(file, "{}", std::process::id()));
        Ok(InstanceLock {
            _file: file,
            dir: dir.to_path_buf(),
        })
    }
}

impl Server {
    /// Binds the socket and starts accepting clients; events go to `events`, wrapped
    /// by `wrap` so they fit the daemon's own event type. `lock`, taken for the
    /// same socket, makes sure no other daemon uses it: a socket left there is
    /// stale and replaced.
    pub fn start<E: Send + 'static>(
        path: &Path,
        lock: &InstanceLock,
        events: Sender<E>,
        wrap: fn(ServerEvent) -> E,
    ) -> Result<Server, BindError> {
        let dir = prepare_dir(path).map_err(BindError::Io)?;
        assert_eq!(dir, lock.dir.as_path(), "lock taken for another socket");
        // A daemon from before the lock existed, started since the lock was
        // taken; `acquire` already looked once.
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
                        let _ = events.send(wrap(ServerEvent::Disconnected(id)));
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
                let mut warned = false;
                loop {
                    // Only a daemon of the same user can listen there.
                    let dir = path.parent().unwrap_or(Path::new("/"));
                    let private = match check_private_dir(dir) {
                        Ok(()) => true,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                        Err(e) => {
                            if !warned {
                                tracing::warn!("connexion au démon refusée : {e}");
                                warned = true;
                            }
                            false
                        }
                    };
                    if private
                        && let Ok(stream) = UnixStream::connect(&path)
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

    /// A temporary directory standing for `$XDG_RUNTIME_DIR`: the user's alone.
    fn runtime_dir() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        tmp
    }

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
        let tmp = runtime_dir();
        let path = tmp.path().join("d/s.sock");
        let (tx, rx) = channel();
        let lock = InstanceLock::acquire(&path).unwrap();
        let server = Server::start(&path, &lock, tx, |e| e).unwrap();
        assert!(matches!(
            Server::start(&path, &lock, channel().0, |e: ServerEvent| e),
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
        // The AlreadyRunning probe above connected too, and its disconnection
        // may be reported before or after the client connects: the client is
        // the last one connected when its request arrives.
        let mut alive = Vec::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(3)).unwrap() {
                ServerEvent::Connected(c) => alive.push(c),
                ServerEvent::Disconnected(c) => alive.retain(|&a| a != c),
                ServerEvent::Request(c, Request::Layer { layer, .. }) => {
                    assert_eq!((Some(&c), layer.as_str()), (alive.last(), "Dev"));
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
        // A client that goes away is reported, so that its keys held are
        // called off.
        let raw = UnixStream::connect(&path).unwrap();
        let id = loop {
            if let ServerEvent::Connected(c) = rx.recv_timeout(Duration::from_secs(3)).unwrap() {
                break c;
            }
        };
        drop(raw);
        loop {
            if let ServerEvent::Disconnected(c) = rx.recv_timeout(Duration::from_secs(3)).unwrap()
                && c == id
            {
                break;
            }
        }
        let mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    /// One daemon at a time: the second stops at the lock, before touching the
    /// socket; once the first is gone, its stale socket is replaced.
    #[test]
    fn instance_lock_is_exclusive() {
        let tmp = runtime_dir();
        let path = tmp.path().join("d/s.sock");
        let first = InstanceLock::acquire(&path).unwrap();
        assert!(matches!(
            InstanceLock::acquire(&path),
            Err(BindError::Locked(_))
        ));
        // A socket nobody listens on any more.
        drop(UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        drop(first);
        let lock = InstanceLock::acquire(&path).unwrap();
        let server = Server::start(&path, &lock, channel().0, |e: ServerEvent| e).unwrap();
        assert!(UnixStream::connect(&path).is_ok());
        drop(server);
    }

    /// A daemon from before the lock existed listens without holding it: the
    /// new one finds it when taking the lock, before anything else starts, and
    /// leaves the lock free.
    #[test]
    fn lockless_daemon_is_found_by_the_lock() {
        let tmp = runtime_dir();
        let path = tmp.path().join("d/s.sock");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::set_permissions(
            path.parent().unwrap(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let old = UnixListener::bind(&path).unwrap();
        assert!(matches!(
            InstanceLock::acquire(&path),
            Err(BindError::AlreadyRunning(_))
        ));
        drop(old);
        let lock = InstanceLock::acquire(&path).unwrap();
        drop(Server::start(&path, &lock, channel().0, |e: ServerEvent| e).unwrap());
    }

    /// No socket in a directory others can enter or that is not the user's.
    #[test]
    fn shared_directories_are_refused() {
        let tmp = runtime_dir();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let path = tmp.path().join("d/s.sock");
        assert!(matches!(
            InstanceLock::acquire(&path),
            Err(BindError::Io(_))
        ));
        assert!(InstanceLock::acquire(Path::new("/tmp/deckoder/s.sock")).is_err());
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(InstanceLock::acquire(&path).is_ok());
    }
}
