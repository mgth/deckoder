//! deckoderd: drives a Stream Deck from a profile directory.
//!
//! ```text
//! deckoderd [run] [--no-device]        drive the deck, reload the profile on change
//! deckoderd check                      list the problems of the profile (exit 1 if any)
//! deckoderd snapshot -o deck.png       render the deck to an image, no device needed
//!           [--press 4,2 --press …]    after simulating these presses (dry run)
//! deckoderd luau-defs [-o file]        type definitions of the script API, for luau-lsp
//! ```

mod apps;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use deckoder_device::{DeviceCommand, DeviceEvent};
use deckoder_engine::{Engine, Grid, Input, Network, favicon};
use deckoder_ipc::apps::{AppEvent, AppServer, ToApp};
use deckoder_ipc::{InstanceLock, Notice, Request, Server, ServerEvent};
use deckoder_model::WindowInfo;
use deckoder_model::{Pos, Profile};
use deckoder_platform::{KWin, Layout, Platform, RecordingPlatform, SystemPlatform};
use deckoder_render::Renderer;
use notify::{EventKind, RecursiveMode, Watcher};

/// Time the profile must stay unchanged before it is reloaded: an editor saving a
/// file often writes it in several steps.
const RELOAD_DELAY: Duration = Duration::from_millis(250);
/// Longest wait of the main loop.
const POLL: Duration = Duration::from_millis(50);
/// The answer of the scripts' requests in `check` and `snapshot`.
const SIMULATION: &str = "simulation hors ligne : aucune requête n'est envoyée";
const SIMULATION_READS: &str =
    "simulation : seules les lectures (GET, HEAD, net.connect) sont envoyées";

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
    /// List the problems of the profile, as the deck would run it (generated
    /// layers, first script ticks; nothing launched). Exits with 1 if any.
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

fn main() -> Result<ExitCode> {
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
    let ok = |()| ExitCode::SUCCESS;
    match cli.command.unwrap_or(Cmd::Run { no_device: false }) {
        Cmd::Run { no_device } => run(dir, no_device).map(ok),
        Cmd::Check => check(dir).map(|clean| {
            if clean {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }),
        Cmd::LuauDefs { output: None } => {
            print!("{}", deckoder_script::LUAU_DEFINITIONS);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::LuauDefs { output: Some(path) } => {
            std::fs::write(&path, deckoder_script::LUAU_DEFINITIONS)
                .with_context(|| format!("écriture de {}", path.display()))?;
            println!("définitions écrites dans {}", path.display());
            Ok(ExitCode::SUCCESS)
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
        )
        .map(ok),
    }
}

fn default_profile_dir() -> Result<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .context("ni XDG_CONFIG_HOME ni HOME ne sont définis")?;
    Ok(config.join("deckoder"))
}

/// Reads the profile, without reporting its warnings.
fn open(dir: &Path) -> Result<Profile> {
    if !dir.is_dir() {
        bail!(
            "le profil {} n'existe pas. Pour partir de l'exemple : cp -r examples/profile {}",
            dir.display(),
            dir.display()
        );
    }
    Profile::load(dir).map_err(|e| anyhow::anyhow!("profil illisible :\n{e}"))
}

fn load(dir: &Path) -> Result<Profile> {
    let profile = open(dir)?;
    for w in profile.warnings() {
        tracing::warn!("{w}");
    }
    Ok(profile)
}

/// Problems of the profile as the deck runs it: an engine that records actions
/// instead of running them generates the layers, ticks the scripts once, and
/// the keys of the first screen are drawn.
fn find_problems(profile: Profile) -> (Engine, Vec<String>) {
    // A simulation: its scripts reach no network, from their `init` on.
    let platform = Box::new(RecordingPlatform::default());
    let mut engine = Engine::with_network(
        profile,
        Grid::XL,
        platform,
        Network::Offline(SIMULATION.into()),
    );
    engine.set_device_colors(true);
    engine.tick(Instant::now());
    // The profile with its generated layers.
    let mut out = engine.profile().warnings();
    out.extend(engine.color_errors().iter().cloned());
    out.extend(engine.script_errors().into_iter().map(|e| match &e.key {
        Some((layer, pos)) => format!("calque « {layer} », touche {pos} : {}", e.message),
        None => format!("{} : {}", e.script, e.message),
    }));
    // What the deck would show: icons that cannot be found or read, images
    // missing from an SVG icon, fonts… (The engine only logs them as it draws.)
    let grid = engine.grid();
    let profile = engine.profile();
    let mut renderer = Renderer::new(profile.settings.render.clone());
    for i in 0..grid.key_count() {
        let pos = Pos::from_index(i, grid.cols);
        if let Some(a) = engine.appearance(pos) {
            let drawn = renderer.render(&a, &profile.dir, grid.key_size);
            out.extend(
                drawn
                    .warnings
                    .into_iter()
                    .chain(drawn.resource_warnings)
                    .map(|w| format!("touche {pos} : {w}")),
            );
        }
    }
    (engine, out)
}

/// Prints the layers and the problems of the profile; true if there are none.
fn check(dir: PathBuf) -> Result<bool> {
    let profile = open(&dir)?;
    let (engine, problems) = find_problems(profile);
    for p in &problems {
        tracing::warn!("{p}");
    }
    for line in report(&dir, &engine, &problems) {
        println!("{line}");
    }
    Ok(problems.is_empty())
}

/// What `check` prints: the layers as the daemon starts with them, then the
/// count of problems.
fn report(dir: &Path, engine: &Engine, problems: &[String]) -> Vec<String> {
    let layers = &engine.profile().layers;
    let mut out = vec![format!(
        "Profil {} : {} calques",
        dir.display(),
        layers.len()
    )];
    for layer in layers.values() {
        // The stack as built, exclusive groups applied.
        let start = if engine.stack().is_visible(&layer.name) {
            " (visible au démarrage)"
        } else {
            ""
        };
        let generated = if layer.generated { ", généré" } else { "" };
        out.push(format!(
            "  {} : {} touches{generated}{start}",
            layer.name,
            layer.buttons.len()
        ));
    }
    out.push(if problems.is_empty() {
        "Aucun problème.".into()
    } else {
        format!("{} problème(s), détaillés ci-dessus.", problems.len())
    });
    out
}

fn snapshot(
    dir: PathBuf,
    output: PathBuf,
    presses: &[Pos],
    grid: Grid,
    device_colors: bool,
) -> Result<()> {
    let profile = load(&dir)?;
    // A simulation: from their `init` on, its scripts only send safe reads
    // (GET, HEAD, bare connections), so that the image shows live data while
    // nothing that acts goes out next to the deck's own requests.
    let platform = Box::new(RecordingPlatform::default());
    let mut engine = Engine::with_network(
        profile,
        grid,
        platform,
        Network::ReadOnly(SIMULATION_READS.into()),
    );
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
    // One daemon at a time, decided before anything acts on the desktop.
    let socket = deckoder_ipc::socket_path();
    let instance = InstanceLock::acquire(&socket).map_err(|e| match e {
        deckoder_ipc::BindError::Locked(_) | deckoder_ipc::BindError::AlreadyRunning(_) => {
            anyhow::anyhow!("{e} : rien n'a été lancé")
        }
        e => anyhow::anyhow!("répertoire d'exécution : {e}"),
    })?;
    let (profile, watcher, fs_rx) =
        load_watched::<notify::RecommendedWatcher>(&dir, notify::Config::default(), load)?;
    let mut brightness = profile.settings.brightness;
    let mut lock_brightness = profile.settings.lock_brightness;
    let mut keyboard = profile.settings.keyboard.clone();
    let (tx, rx) = channel();
    let (quit, stopping) = (tx.clone(), Arc::new(AtomicBool::new(false)));
    let stop = stopping.clone();
    ctrlc::set_handler(move || {
        stop.store(true, Ordering::SeqCst);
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
    // The lock state is known before the scripts start and the deck lights up.
    let (lock_tx, lock_rx) = channel();
    // Unknown (no session bus yet…) counts as locked until known.
    let locked = deckoder_platform::session::watch_lock(lock_tx);
    forward(lock_rx, tx.clone(), Event::Locked);

    let layout = Layout::detect(&keyboard);
    tracing::info!("clavier : disposition {} {}", layout.layout, layout.variant);
    let platform = Arc::new(SystemPlatform::new(kwin, layout));
    // The scripts' init runs in Engine::new, before the engine can be told.
    platform.set_locked(locked);
    let Some(mut engine) = start_engine(profile, Box::new(platform.clone()), &stopping) else {
        tracing::info!("arrêt avant le lancement des scripts");
        return Ok(());
    };
    engine.set_locked(locked);
    if let Some(dir) = favicon::cache_dir() {
        engine.enable_favicons(dir);
    }
    engine.set_device_colors(true);

    // Dropped when the daemon stops.
    let _watcher = watcher;
    tracing::info!(
        "profil {} chargé ; modifications rechargées à chaud",
        dir.display()
    );

    let server = Server::start(&socket, &instance, tx.clone(), Event::Ipc)?;
    tracing::info!("éditeur : connexion sur {}", socket.display());

    let apps_socket = deckoder_ipc::apps::socket_path();
    let app_server = AppServer::start(&apps_socket, &instance, tx.clone(), Event::App)?;
    let mut apps = apps::Apps::new(apps::Apps::default_icon_dir());
    tracing::info!("applications : connexion sur {}", apps_socket.display());

    let (dev_tx, dev_rx) = channel();
    let first_brightness = if locked { lock_brightness } else { brightness };
    let device = (!no_device).then(|| deckoder_device::spawn(dev_tx, first_brightness));
    if no_device {
        tracing::info!("sans Stream Deck : seul l'éditeur appuie sur les touches");
    }
    forward(dev_rx, tx, Event::Device);
    let commands = match &device {
        Some(d) => d.commands.clone(),
        None => channel().0,
    };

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
                // Keys held when the deck went away will never be released;
                // those an editor holds still will be.
                engine.cancel_from(Input::Deck);
                device_notice = Notice::Device {
                    connected: false,
                    model: None,
                };
                server.broadcast(&device_notice);
            }
            Ok(Event::Window(w)) => {
                // The application that owns the new window comes with it.
                let app = apps.focused_app(w.as_ref());
                engine.set_focus(w, app);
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
                platform.set_locked(locked);
                engine.set_locked(locked);
                let b = if locked { lock_brightness } else { brightness };
                let _ = commands.send(DeviceCommand::SetBrightness(b));
            }
            Ok(Event::Device(DeviceEvent::Failed(e))) => bail!("Stream Deck : {e}"),
            Ok(Event::Device(DeviceEvent::KeyDown(i))) => engine.key_down(i as usize),
            Ok(Event::Device(DeviceEvent::KeyUp(i))) => engine.key_up(i as usize),
            Ok(Event::Ipc(ServerEvent::Connected(id))) => {
                server.send_to(id, &device_notice);
                server.send_to(id, &last_stack);
                server.send_to(id, &last_apps);
            }
            Ok(Event::Ipc(ServerEvent::Disconnected(id))) => {
                // The editor went away with keys held: no release will come.
                engine.cancel_from(Input::Client(id));
            }
            Ok(Event::Ipc(ServerEvent::Request(id, req))) => match req {
                Request::Press { pos } => engine.press_from(Input::Client(id), pos),
                Request::Release { pos } => engine.release_from(Input::Client(id), pos),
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

/// File events of the profile directory.
type FileEvents = Receiver<notify::Result<notify::Event>>;

/// Watches the profile directory, then reads the profile with `read`: a save
/// made while it is read, or before the main loop starts, is a change the
/// main loop reloads.
fn load_watched<W: Watcher>(
    dir: &Path,
    config: notify::Config,
    read: impl FnOnce(&Path) -> Result<Profile>,
) -> Result<(Profile, W, FileEvents)> {
    let (fs_tx, fs_rx) = channel();
    let watcher = W::new(fs_tx, config)
        .context("surveillance des fichiers")
        .and_then(|mut w| {
            w.watch(dir, RecursiveMode::Recursive)
                .with_context(|| format!("surveillance de {}", dir.display()))?;
            Ok(w)
        });
    // A missing or unreadable profile is the error to report.
    let profile = read(dir)?;
    Ok((profile, watcher?, fs_rx))
}

/// The daemon's engine, whose construction runs the scripts' `init`, unless
/// a stop was asked meanwhile (SIGTERM during the KWin or session bus
/// start-up, or while a secret is read from the keyring): an `init` must not
/// launch or type anything after it. The engine looks at `stopping` before
/// each `init` and each action; `None` if the daemon is to stop.
fn start_engine(
    profile: Profile,
    platform: Box<dyn Platform>,
    stopping: &Arc<AtomicBool>,
) -> Option<Engine> {
    if stopping.load(Ordering::SeqCst) {
        return None;
    }
    let engine = Engine::with_stop(profile, Grid::XL, platform, stopping.clone());
    (!engine.stopping()).then_some(engine)
}

fn stack_notice(engine: &Engine) -> Notice {
    Notice::Stack {
        order: engine.stack().order().to_vec(),
        visible: engine.stack().visible(),
    }
}

/// Drains file events; true if any of them changed the profile.
fn profile_changed(rx: &FileEvents) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, rel: &str, text: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    /// `check` looks at the generated layers and the first tick, which a look at
    /// the files alone misses.
    #[test]
    fn check_sees_generated_layers_and_first_tick() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(dir, "deck.toml", "stack = [\"Main\", \"Gen\"]\n");
        write(
            dir,
            "layers/Main.toml",
            "[buttons.\"1,1\"]\nscript = \"casse\"\n",
        );
        write(
            dir,
            "scripts/casse.luau",
            "return { every = 1, tick = function(key) error(\"panne au tick\") end }\n",
        );
        write(
            dir,
            "layers/Gen.luau",
            "return { buttons = { [pos(2, 2)] = { action = { type = \"layer\", op = \"show\", layer = \"Fantome\" } } } }\n",
        );
        let profile = open(dir).unwrap();
        assert!(profile.warnings().is_empty(), "{:?}", profile.warnings());
        let (_, problems) = find_problems(profile);
        assert!(
            problems.iter().any(|p| p.contains("Fantome")),
            "{problems:?}"
        );
        assert!(
            problems.iter().any(|p| p.contains("panne au tick")),
            "{problems:?}"
        );
        assert!(!check(dir.to_path_buf()).unwrap());

        let clean = tempfile::tempdir().unwrap();
        write(clean.path(), "deck.toml", "stack = [\"Main\"]\n");
        write(clean.path(), "layers/Main.toml", "fill = [\"1,1\"]\n");
        assert!(check(clean.path().to_path_buf()).unwrap());
    }

    /// `check` draws the first screen: a visible key whose icon is missing is a
    /// problem, as on the deck; the same icon on a hidden layer is not drawn.
    #[test]
    fn check_draws_the_first_screen() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(dir, "deck.toml", "stack = [\"Main\"]\n");
        write(
            dir,
            "layers/Main.toml",
            "[buttons.\"1,1\"]\nicon = \"icons/absente.svg\"\n",
        );
        write(
            dir,
            "layers/Cache.toml",
            "[buttons.\"1,2\"]\nicon = \"icons/autre.svg\"\n",
        );
        let (_, problems) = find_problems(open(dir).unwrap());
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains("1,1") && problems[0].contains("absente.svg"),
            "{problems:?}"
        );
        assert!(!check(dir.to_path_buf()).unwrap());
    }

    /// An image missing from inside a visible SVG icon is a problem of the key,
    /// as the deck draws the icon without it.
    #[test]
    fn check_sees_images_missing_from_an_icon() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(dir, "deck.toml", "stack = [\"Main\"]\n");
        write(
            dir,
            "layers/Main.toml",
            "[buttons.\"1,2\"]\nicon = \"icons/cadre.svg\"\n",
        );
        write(
            dir,
            "icons/cadre.svg",
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="photo.png"/></svg>"#,
        );
        let (_, problems) = find_problems(open(dir).unwrap());
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("touche 1,2 : ") && problems[0].contains("« photo.png »"),
            "{problems:?}"
        );
        assert!(!check(dir.to_path_buf()).unwrap());
    }

    /// An image inside a visible SVG icon whose header reads but whose pixels
    /// do not (a truncated PNG) is a problem of the key too: the deck draws
    /// the icon without it.
    #[test]
    fn check_sees_broken_images_of_an_icon() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(dir, "deck.toml", "stack = [\"Main\"]\n");
        write(
            dir,
            "layers/Main.toml",
            "[buttons.\"1,3\"]\nicon = \"icons/cadre.svg\"\n",
        );
        write(
            dir,
            "icons/cadre.svg",
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="coupee.png"/></svg>"#,
        );
        // A PNG cut after its header: the signature and IHDR, 8 by 8 RGBA.
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&[0, 0, 0, 8, 0, 0, 0, 8, 8, 6, 0, 0, 0]);
        png.extend_from_slice(&[0; 4]);
        std::fs::write(dir.join("icons/coupee.png"), png).unwrap();
        let (_, problems) = find_problems(open(dir).unwrap());
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("touche 1,3 : ") && problems[0].contains("« coupee.png »"),
            "{problems:?}"
        );
        assert!(!check(dir.to_path_buf()).unwrap());
    }

    /// SVG markup as an icon, with an embedded PNG whose pixels do not decode:
    /// a problem of the key, as for an icon file.
    #[test]
    fn check_sees_broken_images_of_inline_markup() {
        // A PNG cut after its header: the signature and IHDR, 8 by 8 RGBA.
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&[0, 0, 0, 8, 0, 0, 0, 8, 8, 6, 0, 0, 0]);
        png.extend_from_slice(&[0; 4]);
        const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut b64 = String::new();
        for chunk in png.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
            for i in 0..4 {
                b64.push(if i <= chunk.len() {
                    ABC[(n >> (18 - 6 * i) & 63) as usize] as char
                } else {
                    '='
                });
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(dir, "deck.toml", "stack = [\"Main\"]\n");
        write(
            dir,
            "layers/Main.toml",
            &format!(
                r#"[buttons."1,4"]
icon = '<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="data:image/png;base64,{b64}"/></svg>'
"#
            ),
        );
        let (_, problems) = find_problems(open(dir).unwrap());
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("touche 1,4 : ") && problems[0].contains("image/png"),
            "{problems:?}"
        );
        assert!(!check(dir.to_path_buf()).unwrap());
    }

    /// An embedded image whose Base64 text is cut short, in markup or in an
    /// icon file: usvg drops it before decoding anything, and it is still a
    /// problem of the key.
    #[test]
    fn check_sees_undecodable_data_urls() {
        // Nine characters: one past a whole Base64 group.
        let image = r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="data:image/png;base64,iVBORw0KG"/></svg>"#;
        // usvg also draws it without the SVG namespace.
        let bare = r#"<svg width="10" height="10"><image width="10" height="10" href="data:image/png;base64,iVBORw0KG"/></svg>"#;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(dir, "deck.toml", "stack = [\"Main\"]\n");
        write(
            dir,
            "layers/Main.toml",
            &format!(
                "[buttons.\"1,5\"]\nicon = '{image}'\n\n[buttons.\"1,6\"]\nicon = \"icons/coupe.svg\"\n\n\
                 [buttons.\"1,7\"]\nicon = '{bare}'\n\n[buttons.\"1,8\"]\nicon = \"icons/nue.svg\"\n"
            ),
        );
        write(dir, "icons/coupe.svg", image);
        write(dir, "icons/nue.svg", bare);
        let (_, problems) = find_problems(open(dir).unwrap());
        assert_eq!(problems.len(), 4, "{problems:?}");
        for (p, key) in problems.iter().zip(["1,5", "1,6", "1,7", "1,8"]) {
            assert!(
                p.starts_with(&format!("touche {key} : ")) && p.contains("Base64"),
                "{problems:?}"
            );
        }
        assert!(!check(dir.to_path_buf()).unwrap());
    }

    /// A stop asked before the engine starts (SIGTERM during the KWin or
    /// session bus start-up): no script `init` runs, so nothing is typed.
    #[test]
    fn a_pending_stop_runs_no_init() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(dir, "deck.toml", "stack = [\"Main\"]\n");
        write(
            dir,
            "layers/Main.toml",
            "[buttons.\"1,1\"]\nscript = \"tape\"\n",
        );
        write(
            dir,
            "scripts/tape.luau",
            "return { init = function(key) deck.keys(\"x\") end }",
        );
        let started = |stop: bool| {
            let rec = Arc::new(RecordingPlatform::default());
            let engine = start_engine(
                open(dir).unwrap(),
                Box::new(rec.clone()),
                &Arc::new(AtomicBool::new(stop)),
            );
            if let Some(e) = &engine {
                assert!(e.script_errors().is_empty(), "{:?}", e.script_errors());
            }
            let keys = rec.keys.lock().unwrap().clone();
            (engine.is_some(), keys)
        };
        assert_eq!(started(false), (true, vec!["x".to_string()]));
        assert_eq!(started(true), (false, Vec::new()));
    }

    /// A keyring that answers every secret, and asks the daemon to stop while
    /// it looks one up if `stop_on_lookup`: SIGTERM during the blocking
    /// lookup `Engine::new` makes for a key's `secret` parameter.
    struct Keyring {
        rec: Arc<RecordingPlatform>,
        stop: Arc<AtomicBool>,
        stop_on_lookup: bool,
    }

    impl Platform for Keyring {
        fn launch(
            &self,
            req: &deckoder_platform::LaunchRequest,
        ) -> Result<(), deckoder_platform::PlatformError> {
            self.rec.launch(req)
        }
        fn open(&self, target: &str) -> Result<(), deckoder_platform::PlatformError> {
            self.rec.open(target)
        }
        fn keys(&self, spec: &str) -> Result<(), deckoder_platform::PlatformError> {
            self.rec.keys(spec)
        }
        fn type_text(&self, text: &str) -> Result<(), deckoder_platform::PlatformError> {
            self.rec.type_text(text)
        }
        fn set_volume(
            &self,
            device: deckoder_model::AudioDevice,
            change: deckoder_model::VolumeChange,
        ) -> Result<(), deckoder_platform::PlatformError> {
            self.rec.set_volume(device, change)
        }
        fn volume(&self, _: deckoder_model::AudioDevice) -> Option<deckoder_platform::Volume> {
            None
        }
        fn secret(&self, _: &str) -> Result<Option<String>, String> {
            if self.stop_on_lookup {
                self.stop.store(true, Ordering::SeqCst);
            }
            Ok(Some("jeton".into()))
        }
    }

    /// A stop asked while the engine reads a key's secret from the keyring,
    /// before that key's `init`: the `init` runs no more, nothing is typed.
    #[test]
    fn a_stop_during_a_secret_lookup_runs_no_init() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(dir, "deck.toml", "stack = [\"Main\"]\n");
        write(
            dir,
            "layers/Main.toml",
            "[buttons.\"1,1\"]\nscript = \"tape\"\nparams = { cle = \"pve\" }\n",
        );
        write(
            dir,
            "scripts/tape.luau",
            r#"return {
                button = { label = "T", params = { { name = "cle", kind = "secret" } } },
                init = function(key) deck.keys(key.params.cle or "aucun") end,
            }"#,
        );
        let started = |stop_on_lookup: bool| {
            let rec = Arc::new(RecordingPlatform::default());
            let stop = Arc::new(AtomicBool::new(false));
            let keyring = Keyring {
                rec: rec.clone(),
                stop: stop.clone(),
                stop_on_lookup,
            };
            let engine = start_engine(open(dir).unwrap(), Box::new(keyring), &stop);
            if let Some(e) = &engine {
                assert!(e.script_errors().is_empty(), "{:?}", e.script_errors());
            }
            let keys = rec.keys.lock().unwrap().clone();
            (engine.is_some(), keys)
        };
        assert_eq!(started(false), (true, vec!["jeton".to_string()]));
        assert_eq!(started(true), (false, Vec::new()));
    }

    /// The profile directory is watched before the profile is read: an
    /// editor's save right after the read is a change to reload.
    #[test]
    fn a_save_during_the_first_read_is_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(dir, "deck.toml", "stack = [\"Main\"]\n");
        write(dir, "layers/Main.toml", "[buttons.\"1,1\"]\ntext = \"A\"\n");
        // Polled: inotify watches may all be taken on a developer's machine.
        let config = notify::Config::default()
            .with_poll_interval(Duration::from_millis(20))
            .with_compare_contents(true);
        let (profile, _watcher, events) =
            load_watched::<notify::PollWatcher>(dir, config.clone(), |d| {
                let p = open(d)?;
                write(d, "layers/Main.toml", "[buttons.\"1,1\"]\ntext = \"B\"\n");
                Ok(p)
            })
            .unwrap();
        let text = &profile.layers["Main"].buttons[&"1,1".parse().unwrap()]
            .appearance
            .text;
        assert_eq!(text.as_deref(), Some("A"));
        let end = Instant::now() + Duration::from_secs(5);
        while !profile_changed(&events) {
            assert!(Instant::now() < end, "the save was missed");
            std::thread::sleep(Duration::from_millis(20));
        }
        // A missing profile is reported as such, not as a watch failure.
        let gone = dir.join("absent");
        let e = load_watched::<notify::PollWatcher>(&gone, config, open)
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("n'existe pas"), "{e}");
    }

    /// Two layers of an exclusive group in the start-up stack: only the one the
    /// daemon shows is announced as visible.
    #[test]
    fn check_reports_the_stack_as_built() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(
            dir,
            "deck.toml",
            "stack = [\"Main\", \"A\", \"B\"]\n\n[groups]\nmenu = [\"A\", \"B\"]\n",
        );
        for name in ["Main", "A", "B"] {
            write(dir, &format!("layers/{name}.toml"), "fill = [\"1,1\"]\n");
        }
        let (engine, problems) = find_problems(open(dir).unwrap());
        assert!(problems.is_empty(), "{problems:?}");
        let lines = report(dir, &engine, &problems);
        let visible = |name: &str| {
            lines
                .iter()
                .find(|l| l.starts_with(&format!("  {name} :")))
                .unwrap()
                .contains("visible au démarrage")
        };
        assert!(visible("Main") && visible("B"), "{lines:?}");
        assert!(!visible("A"), "{lines:?}");
    }
}
