//! deckoderd: drives a Stream Deck from a profile directory.
//!
//! ```text
//! deckoderd [run] [--no-device]        drive the deck, reload the profile on change
//! deckoderd check                      load the profile and list its problems
//! deckoderd snapshot -o deck.png       render the deck to an image, no device needed
//!           [--press 4,2 --press …]    after simulating these presses (dry run)
//! deckoderd luau-defs [-o file]        type definitions of the script API, for luau-lsp
//! ```

mod apps;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use deckoder_device::{DeviceCommand, DeviceEvent};
use deckoder_engine::{Engine, Grid, favicon};
use deckoder_ipc::apps::{AppEvent, AppServer, ToApp};
use deckoder_ipc::{Notice, Request, Server, ServerEvent};
use deckoder_model::WindowInfo;
use deckoder_model::{Pos, Profile};
use deckoder_platform::{KWin, Layout, RecordingPlatform, SystemPlatform};
use notify::{EventKind, RecursiveMode, Watcher};

/// Time the profile must stay unchanged before it is reloaded: an editor saving a
/// file often writes it in several steps.
const RELOAD_DELAY: Duration = Duration::from_millis(250);
/// Longest wait of the main loop.
const POLL: Duration = Duration::from_millis(50);

#[derive(Parser)]
#[command(version, about = "Pilote un Stream Deck à partir d'un profil Deckoder")]
struct Cli {
    /// Profile directory (default: $XDG_CONFIG_HOME/deckoder).
    #[arg(long, short, global = true)]
    profile: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Drive the deck (default).
    Run {
        /// Do not open the Stream Deck: the editor's test mode becomes the only
        /// way to press keys (a virtual deck).
        #[arg(long)]
        no_device: bool,
    },
    /// Load the profile and list its problems.
    Check,
    /// Render the deck to a PNG without a device.
    Snapshot {
        #[arg(long, short)]
        output: PathBuf,
        /// Keys to press first, `row,col`, in order. Launches are only simulated.
        #[arg(long)]
        press: Vec<Pos>,
        #[arg(long, default_value_t = 4)]
        rows: u8,
        #[arg(long, default_value_t = 8)]
        cols: u8,
        #[arg(long, default_value_t = 96)]
        key_size: u32,
        /// Apply the deck's colour correction (LUT, ClearType), as on the device.
        #[arg(long)]
        device_colors: bool,
    },
    /// Write the type definitions of the script API, for luau-lsp.
    LuauDefs {
        /// File to write (default: standard output).
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        // No colour codes in the journal when run as a service.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();

    let cli = Cli::parse();
    let dir = match cli.profile {
        Some(d) => d,
        None => default_profile_dir()?,
    };
    match cli.command.unwrap_or(Cmd::Run { no_device: false }) {
        Cmd::Run { no_device } => run(dir, no_device),
        Cmd::Check => check(dir),
        Cmd::LuauDefs { output: None } => {
            print!("{}", deckoder_script::LUAU_DEFINITIONS);
            Ok(())
        }
        Cmd::LuauDefs { output: Some(path) } => {
            std::fs::write(&path, deckoder_script::LUAU_DEFINITIONS)
                .with_context(|| format!("écriture de {}", path.display()))?;
            println!("définitions écrites dans {}", path.display());
            Ok(())
        }
        Cmd::Snapshot {
            output,
            press,
            rows,
            cols,
            key_size,
            device_colors,
        } => snapshot(
            dir,
            output,
            &press,
            Grid {
                rows,
                cols,
                key_size,
            },
            device_colors,
        ),
    }
}

fn default_profile_dir() -> Result<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .context("ni XDG_CONFIG_HOME ni HOME ne sont définis")?;
    Ok(config.join("deckoder"))
}

fn load(dir: &PathBuf) -> Result<Profile> {
    if !dir.is_dir() {
        bail!(
            "le profil {} n'existe pas. Pour partir de l'exemple : cp -r examples/profile {}",
            dir.display(),
            dir.display()
        );
    }
    let profile = Profile::load(dir).map_err(|e| anyhow::anyhow!("profil illisible :\n{e}"))?;
    for w in profile.warnings() {
        tracing::warn!("{w}");
    }
    Ok(profile)
}

fn check(dir: PathBuf) -> Result<()> {
    let profile = load(&dir)?;
    let mut engine = Engine::new(
        profile.clone(),
        Grid::XL,
        Box::new(RecordingPlatform::default()),
    );
    engine.set_device_colors(true);
    let color_errors = engine.color_errors().len();
    let script_errors = engine.script_errors();
    for e in &script_errors {
        match &e.key {
            Some((layer, pos)) => {
                tracing::warn!("calque « {layer} », touche {pos} : {}", e.message)
            }
            None => tracing::warn!("{}", e.message),
        }
    }
    println!(
        "Profil {} : {} calques",
        dir.display(),
        profile.layers.len()
    );
    for layer in engine.profile().layers.values() {
        let start = if profile.settings.stack.contains(&layer.name) {
            " (visible au démarrage)"
        } else {
            ""
        };
        let generated = if layer.generated { ", généré" } else { "" };
        println!(
            "  {} : {} touches{generated}{start}",
            layer.name,
            layer.buttons.len()
        );
    }
    let problems = profile.warnings().len() + script_errors.len() + color_errors;
    if problems == 0 {
        println!("Aucun problème.");
    } else {
        println!("{problems} problème(s), détaillés ci-dessus.");
    }
    Ok(())
}

fn snapshot(
    dir: PathBuf,
    output: PathBuf,
    presses: &[Pos],
    grid: Grid,
    device_colors: bool,
) -> Result<()> {
    let profile = load(&dir)?;
    let mut engine = Engine::new(profile, grid, Box::new(RecordingPlatform::default()));
    if device_colors {
        engine.set_device_colors(true);
    }
    engine.tick(Instant::now());
    for &pos in presses {
        engine.press(pos);
        engine.release(pos);
        engine.tick(Instant::now());
    }
    engine
        .snapshot()
        .save(&output)
        .with_context(|| format!("écriture de {}", output.display()))?;
    println!("{}", output.display());
    Ok(())
}

/// Everything the daemon's main loop reacts to.
enum Event {
    Device(DeviceEvent),
    Ipc(ServerEvent),
    /// An application's plugin.
    App(AppEvent),
    /// The window that has the focus (KWin).
    Window(Option<WindowInfo>),
    /// The session was locked or unlocked.
    Locked(bool),
    /// SIGINT or SIGTERM: stop cleanly, unloading the KWin script.
    Quit,
}

/// Forwards a channel's messages into the main loop's.
fn forward<T: Send + 'static>(
    from: Receiver<T>,
    to: std::sync::mpsc::Sender<Event>,
    wrap: fn(T) -> Event,
) {
    std::thread::spawn(move || {
        for m in from {
            if to.send(wrap(m)).is_err() {
                break;
            }
        }
    });
}

fn run(dir: PathBuf, no_device: bool) -> Result<()> {
    let profile = load(&dir)?;
    let mut brightness = profile.settings.brightness;
    let mut lock_brightness = profile.settings.lock_brightness;
    let mut keyboard = profile.settings.keyboard.clone();
    let (tx, rx) = channel();
    let quit = tx.clone();
    ctrlc::set_handler(move || {
        let _ = quit.send(Event::Quit);
    })
    .context("gestion des signaux")?;

    // Windows: KWin tells which one has the focus, and brings programs forward.
    let (win_tx, win_rx) = channel();
    let kwin = match KWin::start(win_tx) {
        Ok(k) => {
            tracing::info!("KWin : suivi du focus actif");
            Some(k)
        }
        Err(e) => {
            tracing::warn!("{e} ; sans KWin, pas de suivi des fenêtres");
            None
        }
    };
    forward(win_rx, tx.clone(), Event::Window);
    let (lock_tx, lock_rx) = channel();
    if let Err(e) = deckoder_platform::session::watch_lock(lock_tx) {
        tracing::warn!("{e} ; le verrouillage de session ne sera pas suivi");
    }
    forward(lock_rx, tx.clone(), Event::Locked);

    let layout = Layout::detect(&keyboard);
    tracing::info!("clavier : disposition {} {}", layout.layout, layout.variant);
    let platform = Arc::new(SystemPlatform::new(kwin, layout));
    let mut engine = Engine::new(profile, Grid::XL, Box::new(platform.clone()));
    if let Some(dir) = favicon::cache_dir() {
        engine.enable_favicons(dir);
    }
    engine.set_device_colors(true);

    let (fs_tx, fs_rx) = channel();
    let mut watcher = notify::recommended_watcher(fs_tx).context("surveillance des fichiers")?;
    watcher
        .watch(&dir, RecursiveMode::Recursive)
        .with_context(|| format!("surveillance de {}", dir.display()))?;
    tracing::info!(
        "profil {} chargé ; modifications rechargées à chaud",
        dir.display()
    );

    let socket = deckoder_ipc::socket_path();
    let server = Server::start(&socket, tx.clone(), Event::Ipc)?;
    tracing::info!("éditeur : connexion sur {}", socket.display());

    let apps_socket = deckoder_ipc::apps::socket_path();
    let app_server = AppServer::start(&apps_socket, tx.clone(), Event::App)?;
    let mut apps = apps::Apps::new(apps::Apps::default_icon_dir());
    tracing::info!("applications : connexion sur {}", apps_socket.display());

    let (dev_tx, dev_rx) = channel();
    let device = (!no_device).then(|| deckoder_device::spawn(dev_tx));
    if no_device {
        tracing::info!("sans Stream Deck : seul l'éditeur appuie sur les touches");
    }
    forward(dev_rx, tx, Event::Device);
    let commands = match &device {
        Some(d) => d.commands.clone(),
        None => channel().0,
    };
    let _ = commands.send(DeviceCommand::SetBrightness(brightness));

    let mut device_notice = Notice::Device {
        connected: false,
        model: None,
    };
    let mut last_stack = stack_notice(&engine);
    let mut last_apps = Notice::Apps { apps: vec![] };
    let mut reload_at: Option<Instant> = None;
    loop {
        // Applications' state to hand to the engine: after their messages and
        // after the focus moves.
        let mut apps_changed = false;
        // Wake up for the next script tick, and at least every 50 ms for the
        // file watcher.
        let wait = engine.next_tick().map_or(POLL, |t| {
            t.saturating_duration_since(Instant::now()).min(POLL)
        });
        match rx.recv_timeout(wait) {
            Ok(Event::Device(DeviceEvent::Connected(info))) => {
                engine.set_grid(Grid {
                    rows: info.rows,
                    cols: info.cols,
                    key_size: info.key_size,
                });
                device_notice = Notice::Device {
                    connected: true,
                    model: Some(info.model),
                };
                server.broadcast(&device_notice);
            }
            Ok(Event::Device(DeviceEvent::Disconnected)) => {
                device_notice = Notice::Device {
                    connected: false,
                    model: None,
                };
                server.broadcast(&device_notice);
            }
            Ok(Event::Window(w)) => {
                engine.set_active_window(w);
                apps_changed = true;
            }
            Ok(Event::App(ev)) => {
                let conn = match &ev {
                    AppEvent::Connected { conn, .. }
                    | AppEvent::Message { conn, .. }
                    | AppEvent::Invalid { conn, .. }
                    | AppEvent::Disconnected { conn } => *conn,
                };
                let reply = apps.handle(ev);
                for m in &reply.send {
                    app_server.send(conn, m);
                }
                if reply.close {
                    app_server.close(conn);
                }
                apps_changed = true;
            }
            Ok(Event::Quit) => {
                tracing::info!("arrêt");
                return Ok(());
            }
            Ok(Event::Locked(locked)) => {
                engine.set_locked(locked);
                let b = if locked { lock_brightness } else { brightness };
                let _ = commands.send(DeviceCommand::SetBrightness(b));
            }
            Ok(Event::Device(DeviceEvent::KeyDown(i))) => engine.key_down(i as usize),
            Ok(Event::Device(DeviceEvent::KeyUp(i))) => engine.key_up(i as usize),
            Ok(Event::Ipc(ServerEvent::Connected(id))) => {
                server.send_to(id, &device_notice);
                server.send_to(id, &last_stack);
                server.send_to(id, &last_apps);
            }
            Ok(Event::Ipc(ServerEvent::Request(_, req))) => match req {
                Request::Press { pos } => engine.press(pos),
                Request::Release { pos } => engine.release(pos),
                Request::Layer { op, layer } => engine.layer_op(op, &layer),
                Request::RefreshFavicon { url } => engine.refresh_favicon(&url),
                Request::SecretsChanged => engine.forget_secrets(),
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("le thread du Stream Deck s'est arrêté"),
        }

        if profile_changed(&fs_rx) {
            reload_at = Some(Instant::now() + RELOAD_DELAY);
        }
        if reload_at.is_some_and(|t| Instant::now() >= t) {
            reload_at = None;
            let notice = match Profile::load(&dir) {
                Ok(profile) => {
                    for w in profile.warnings() {
                        tracing::warn!("{w}");
                    }
                    if profile.settings.brightness != brightness
                        || profile.settings.lock_brightness != lock_brightness
                    {
                        brightness = profile.settings.brightness;
                        lock_brightness = profile.settings.lock_brightness;
                        let b = if engine.is_locked() {
                            lock_brightness
                        } else {
                            brightness
                        };
                        let _ = commands.send(DeviceCommand::SetBrightness(b));
                    }
                    if profile.settings.keyboard != keyboard {
                        keyboard = profile.settings.keyboard.clone();
                        platform.set_layout(Layout::detect(&keyboard));
                    }
                    engine.reload(profile);
                    let errors = engine.script_errors().len();
                    let message = match errors {
                        0 => "profil rechargé".to_string(),
                        n => format!("profil rechargé ; {n} erreur(s) de script"),
                    };
                    tracing::info!("{message}");
                    Notice::Profile { ok: true, message }
                }
                Err(e) => {
                    tracing::error!("profil non rechargé, l'ancien reste actif :\n{e}");
                    Notice::Profile {
                        ok: false,
                        message: e.to_string(),
                    }
                }
            };
            server.broadcast(&notice);
        }

        if apps_changed {
            let window = engine.active_window().cloned();
            for (app, commands) in apps.catalogs(window.as_ref()) {
                engine.set_app_commands(&app, commands);
            }
            engine.set_focused_app(apps.focused_app(window.as_ref()));
            let notice = Notice::Apps {
                apps: apps.summaries(window.as_ref()),
            };
            if notice != last_apps {
                server.broadcast(&notice);
                last_apps = notice;
            }
        }

        engine.tick(Instant::now());
        for inv in engine.take_app_invocations() {
            let window = engine.active_window();
            match apps.route(&inv.app, window) {
                Some(conn) => {
                    tracing::debug!("{} : {}", inv.app, inv.command);
                    app_server.send(
                        conn,
                        &ToApp::Invoke {
                            command: inv.command,
                            args: inv.args,
                        },
                    );
                }
                None => tracing::warn!(
                    "{} n'est pas connecté : commande {} ignorée",
                    inv.app,
                    inv.command
                ),
            }
        }
        let stack = stack_notice(&engine);
        if stack != last_stack {
            server.broadcast(&stack);
            last_stack = stack;
        }
        if matches!(
            device_notice,
            Notice::Device {
                connected: true,
                ..
            }
        ) {
            for (i, img) in engine.updates() {
                let _ = commands.send(DeviceCommand::SetImage(i as u8, img));
            }
        }
    }
}

fn stack_notice(engine: &Engine) -> Notice {
    Notice::Stack {
        order: engine.stack().order().to_vec(),
        visible: engine.stack().visible(),
    }
}

/// Drains file events; true if any of them changed the profile.
fn profile_changed(rx: &Receiver<notify::Result<notify::Event>>) -> bool {
    let mut changed = false;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            Ok(ev) => {
                changed |= matches!(
                    ev.kind,
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                )
            }
            Err(e) => tracing::warn!("surveillance des fichiers : {e}"),
        }
    }
    changed
}
