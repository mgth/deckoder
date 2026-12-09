//! deckoderd: drives a Stream Deck from a profile directory.
//!
//! ```text
//! deckoderd [run] [--no-device]        drive the deck, reload the profile on change
//! deckoderd check                      load the profile and list its problems
//! deckoderd snapshot -o deck.png       render the deck to an image, no device needed
//!           [--press 4,2 --press …]    after simulating these presses (dry run)
//! ```

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use deckoder_device::{DeviceCommand, DeviceEvent};
use deckoder_engine::{Engine, Grid};
use deckoder_ipc::{Notice, Request, Server, ServerEvent};
use deckoder_model::{Pos, Profile};
use deckoder_platform::{RecordingPlatform, SystemPlatform};
use notify::{EventKind, RecursiveMode, Watcher};

/// Time the profile must stay unchanged before it is reloaded: an editor saving a
/// file often writes it in several steps.
const RELOAD_DELAY: Duration = Duration::from_millis(250);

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
    },
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    let dir = match cli.profile {
        Some(d) => d,
        None => default_profile_dir()?,
    };
    match cli.command.unwrap_or(Cmd::Run { no_device: false }) {
        Cmd::Run { no_device } => run(dir, no_device),
        Cmd::Check => check(dir),
        Cmd::Snapshot {
            output,
            press,
            rows,
            cols,
            key_size,
        } => snapshot(
            dir,
            output,
            &press,
            Grid {
                rows,
                cols,
                key_size,
            },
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
    println!(
        "Profil {} : {} calques",
        dir.display(),
        profile.layers.len()
    );
    for layer in profile.layers.values() {
        let start = if profile.settings.stack.contains(&layer.name) {
            " (visible au démarrage)"
        } else {
            ""
        };
        println!("  {} : {} touches{start}", layer.name, layer.buttons.len());
    }
    let warnings = profile.warnings();
    if warnings.is_empty() {
        println!("Aucun problème.");
    } else {
        println!("{} problème(s), détaillés ci-dessus.", warnings.len());
    }
    Ok(())
}

fn snapshot(dir: PathBuf, output: PathBuf, presses: &[Pos], grid: Grid) -> Result<()> {
    let profile = load(&dir)?;
    let mut engine = Engine::new(profile, grid, Box::new(RecordingPlatform::default()));
    for &pos in presses {
        engine.press(pos);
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
}

fn run(dir: PathBuf, no_device: bool) -> Result<()> {
    let profile = load(&dir)?;
    let mut brightness = profile.settings.brightness;
    let mut engine = Engine::new(profile, Grid::XL, Box::new(SystemPlatform));

    let (fs_tx, fs_rx) = channel();
    let mut watcher = notify::recommended_watcher(fs_tx).context("surveillance des fichiers")?;
    watcher
        .watch(&dir, RecursiveMode::Recursive)
        .with_context(|| format!("surveillance de {}", dir.display()))?;
    tracing::info!(
        "profil {} chargé ; modifications rechargées à chaud",
        dir.display()
    );

    let (tx, rx) = channel();
    let socket = deckoder_ipc::socket_path();
    let server = Server::start(&socket, tx.clone(), Event::Ipc)?;
    tracing::info!("éditeur : connexion sur {}", socket.display());

    let (dev_tx, dev_rx) = channel();
    let device = (!no_device).then(|| deckoder_device::spawn(dev_tx));
    if no_device {
        tracing::info!("sans Stream Deck : seul l'éditeur appuie sur les touches");
    }
    std::thread::spawn(move || {
        for ev in dev_rx {
            if tx.send(Event::Device(ev)).is_err() {
                break;
            }
        }
    });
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
    let mut reload_at: Option<Instant> = None;
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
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
            Ok(Event::Device(DeviceEvent::KeyDown(i))) => engine.key_down(i as usize),
            Ok(Event::Device(DeviceEvent::KeyUp(_))) => {}
            Ok(Event::Ipc(ServerEvent::Connected(id))) => {
                server.send_to(id, &device_notice);
                server.send_to(id, &last_stack);
            }
            Ok(Event::Ipc(ServerEvent::Request(_, req))) => match req {
                Request::Press { pos } => engine.press(pos),
                Request::Layer { op, layer } => engine.layer_op(op, &layer),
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
                    if profile.settings.brightness != brightness {
                        brightness = profile.settings.brightness;
                        let _ = commands.send(DeviceCommand::SetBrightness(brightness));
                    }
                    engine.reload(profile);
                    tracing::info!("profil rechargé");
                    Notice::Profile {
                        ok: true,
                        message: "profil rechargé".into(),
                    }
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
