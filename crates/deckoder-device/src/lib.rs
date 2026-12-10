//! Stream Deck access.
//!
//! [`spawn`] starts a thread that owns the device: it waits for a deck to be plugged
//! in, reports key presses and connection changes as [`DeviceEvent`]s, and applies the
//! [`DeviceCommand`]s it receives. Unplugging and replugging is handled; the engine
//! redraws everything on [`DeviceEvent::Connected`].

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use elgato_streamdeck::{StreamDeck, StreamDeckInput, info::Kind};
use image::{DynamicImage, RgbImage, RgbaImage};

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const READ_TIMEOUT: Duration = Duration::from_millis(15);
/// Key images written between two reads of the keys.
const MAX_BATCH: usize = 8;

/// Geometry of the connected deck.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeckInfo {
    pub model: String,
    pub serial: String,
    pub rows: u8,
    pub cols: u8,
    /// Key image size in pixels.
    pub key_size: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceEvent {
    Connected(DeckInfo),
    Disconnected,
    KeyDown(u8),
    KeyUp(u8),
    /// No deck can be driven for now (none plugged in, or it cannot be
    /// opened): the thread keeps looking. Sent once, the first time, so that a
    /// caller waiting for the first deck at start need not wait long.
    Waiting,
    /// The device thread stopped for good: the deck cannot be driven.
    Failed(String),
}

#[derive(Clone, Debug)]
pub enum DeviceCommand {
    /// Image of a key, any size (scaled if needed). Alpha is composed onto black.
    SetImage(u8, RgbaImage),
    /// 0–100. Remembered and applied again after a reconnection.
    SetBrightness(u8),
    Stop,
}

pub struct DeviceHandle {
    pub commands: Sender<DeviceCommand>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for DeviceHandle {
    fn drop(&mut self) {
        let _ = self.commands.send(DeviceCommand::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Starts the device thread. Events go to `events`. `brightness` (0–100) is
/// applied as soon as a deck connects.
pub fn spawn(events: Sender<DeviceEvent>, brightness: u8) -> DeviceHandle {
    let (tx, rx) = channel();
    let thread = std::thread::Builder::new()
        .name("deckoder-device".into())
        .spawn(move || run(events, rx, brightness))
        .expect("spawn device thread");
    DeviceHandle {
        commands: tx,
        thread: Some(thread),
    }
}

fn run(events: Sender<DeviceEvent>, commands: Receiver<DeviceCommand>, mut brightness: u8) {
    let mut hid = match elgato_streamdeck::new_hidapi() {
        Ok(h) => h,
        Err(e) => {
            let message = format!("hidapi indisponible : {e}");
            tracing::error!("{message}");
            let _ = events.send(DeviceEvent::Failed(message));
            return;
        }
    };
    let mut warned_absent = false;
    // Sends `Waiting` the first time; false if nobody listens any more.
    let mut waiting_sent = false;
    let mut report_waiting = |events: &Sender<DeviceEvent>| {
        std::mem::replace(&mut waiting_sent, true) || events.send(DeviceEvent::Waiting).is_ok()
    };
    loop {
        // Waiting for a device, still listening for commands.
        let _ = elgato_streamdeck::refresh_device_list(&mut hid);
        let found = elgato_streamdeck::list_devices(&hid)
            .into_iter()
            .find(|(kind, _)| kind.is_visual() && kind.key_count() > 0);
        let Some((kind, serial)) = found else {
            if !warned_absent {
                tracing::info!("en attente d'un Stream Deck…");
                warned_absent = true;
            }
            if !report_waiting(&events) || !wait(&commands, &mut brightness) {
                return;
            }
            continue;
        };
        warned_absent = false;
        let deck = match StreamDeck::connect(&hid, kind, &serial) {
            Ok(d) => d,
            Err(e) => {
                // E.g. no udev rule: tried again, still stopping on demand.
                tracing::warn!("connexion au Stream Deck {serial} impossible : {e:?}");
                if !report_waiting(&events) || !wait(&commands, &mut brightness) {
                    return;
                }
                continue;
            }
        };
        match drive(&deck, kind, &serial, &events, &commands, &mut brightness) {
            Session::Stop => {
                let _ = deck.clear_all_button_images().and_then(|_| deck.flush());
                return;
            }
            other => {
                if !after_session(other, &events, &commands, &mut brightness) {
                    return;
                }
            }
        }
    }
}

/// What follows a session that did not end on [`Session::Stop`]; false when
/// the thread must stop.
fn after_session(
    session: Session,
    events: &Sender<DeviceEvent>,
    commands: &Receiver<DeviceCommand>,
    brightness: &mut u8,
) -> bool {
    match session {
        Session::Stop => false,
        // Opened but never ready: tried again later, like a deck that cannot
        // be opened, still stopping on demand.
        Session::Unready(reason) => {
            tracing::warn!("Stream Deck ouvert mais inutilisable : {reason}");
            wait(commands, brightness)
        }
        // Was in use: reconnected at once, e.g. after a USB reset.
        Session::Lost(reason) => {
            tracing::warn!("Stream Deck déconnecté : {reason}");
            events.send(DeviceEvent::Disconnected).is_ok()
        }
    }
}

/// Waits [`POLL_INTERVAL`] without a deck, applying the commands that come;
/// false when the thread must stop.
fn wait(commands: &Receiver<DeviceCommand>, brightness: &mut u8) -> bool {
    let until = Instant::now() + POLL_INTERVAL;
    loop {
        match commands.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(DeviceCommand::Stop) | Err(RecvTimeoutError::Disconnected) => return false,
            Ok(DeviceCommand::SetBrightness(b)) => *brightness = b,
            Ok(DeviceCommand::SetImage(..)) => {}
            Err(RecvTimeoutError::Timeout) => return true,
        }
    }
}

enum Session {
    Stop,
    /// Failed before it was reported connected.
    Unready(String),
    /// Failed after it was reported connected.
    Lost(String),
}

/// Images waiting to be written, the latest one per key: an image replaced
/// before it was written is never sent.
struct PendingImages {
    images: Vec<Option<RgbaImage>>,
    /// Where the next batch starts, so that every key gets its turn.
    next: usize,
}

impl PendingImages {
    fn new(keys: usize) -> Self {
        Self {
            images: vec![None; keys],
            next: 0,
        }
    }

    /// Keeps `img` for `key`, replacing the image waiting for it; ignored past
    /// the last key.
    fn set(&mut self, key: u8, img: RgbaImage) {
        if let Some(slot) = self.images.get_mut(key as usize) {
            *slot = Some(img);
        }
    }

    fn is_empty(&self) -> bool {
        self.images.iter().all(Option::is_none)
    }

    /// Takes up to `max` images, going round the keys.
    fn take(&mut self, max: usize) -> Vec<(u8, RgbaImage)> {
        let (n, start) = (self.images.len(), self.next);
        let mut out = Vec::new();
        for i in 0..n {
            if out.len() == max {
                break;
            }
            let key = (start + i) % n;
            if let Some(img) = self.images[key].take() {
                out.push((key as u8, img));
                self.next = (key + 1) % n;
            }
        }
        out
    }
}

fn drive(
    deck: &StreamDeck,
    kind: Kind,
    serial: &str,
    events: &Sender<DeviceEvent>,
    commands: &Receiver<DeviceCommand>,
    brightness: &mut u8,
) -> Session {
    let info = DeckInfo {
        model: format!("{kind:?}"),
        serial: serial.to_owned(),
        rows: kind.row_count(),
        cols: kind.column_count(),
        key_size: kind.key_image_format().size.0 as u32,
    };
    tracing::info!(
        "Stream Deck {} ({}) connecté : {}×{} touches de {} px",
        info.model,
        info.serial,
        info.rows,
        info.cols,
        info.key_size
    );
    let _ = deck.reset();
    if let Err(e) = deck.set_brightness(*brightness) {
        return Session::Unready(format!("{e:?}"));
    }
    if events.send(DeviceEvent::Connected(info)).is_err() {
        return Session::Stop;
    }
    let mut pressed = vec![false; kind.key_count() as usize];
    let mut pending = PendingImages::new(pressed.len());
    let mut last_flush = Instant::now();
    loop {
        // Every command waiting: images only replace those of the same key.
        loop {
            match commands.try_recv() {
                Ok(DeviceCommand::Stop) | Err(TryRecvError::Disconnected) => return Session::Stop,
                Err(TryRecvError::Empty) => break,
                Ok(DeviceCommand::SetBrightness(b)) => {
                    *brightness = b;
                    if let Err(e) = deck.set_brightness(b) {
                        return Session::Lost(format!("{e:?}"));
                    }
                }
                Ok(DeviceCommand::SetImage(key, img)) => pending.set(key, img),
            }
        }
        // A bounded batch, so that the keys are read between two batches.
        let batch = pending.take(MAX_BATCH);
        let dirty = !batch.is_empty();
        for (key, img) in batch {
            if let Err(e) = deck.set_button_image(key, DynamicImage::ImageRgb8(flatten(&img))) {
                return Session::Lost(format!("{e:?}"));
            }
        }
        if dirty || last_flush.elapsed() > Duration::from_millis(500) {
            if let Err(e) = deck.flush() {
                return Session::Lost(format!("{e:?}"));
            }
            last_flush = Instant::now();
        }

        // No waiting while images remain to be written.
        let timeout = if pending.is_empty() {
            READ_TIMEOUT
        } else {
            Duration::ZERO
        };
        match deck.read_input(Some(timeout)) {
            Ok(StreamDeckInput::ButtonStateChange(states)) => {
                for (i, (now, before)) in states.iter().zip(pressed.iter_mut()).enumerate() {
                    if *now != *before {
                        *before = *now;
                        let ev = if *now {
                            DeviceEvent::KeyDown(i as u8)
                        } else {
                            DeviceEvent::KeyUp(i as u8)
                        };
                        if events.send(ev).is_err() {
                            return Session::Stop;
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(e) => return Session::Lost(format!("{e:?}")),
        }
    }
}

/// Composes an RGBA image onto black.
pub fn flatten(img: &RgbaImage) -> RgbImage {
    RgbImage::from_fn(img.width(), img.height(), |x, y| {
        let [r, g, b, a] = img.get_pixel(x, y).0;
        let k = |c: u8| ((c as u16 * a as u16 + 127) / 255) as u8;
        image::Rgb([k(r), k(g), k(b)])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_images_keep_the_latest_per_key_in_bounded_batches() {
        let img = |v: u8| RgbaImage::from_pixel(1, 1, image::Rgba([v, 0, 0, 255]));
        let mut p = PendingImages::new(4);
        assert!(p.is_empty());
        for v in 0..100 {
            p.set(1, img(v));
            p.set(3, img(v));
        }
        p.set(2, img(7));
        p.set(9, img(1));
        let batch = p.take(2);
        assert_eq!(
            batch
                .iter()
                .map(|(k, i)| (*k, i.get_pixel(0, 0).0[0]))
                .collect::<Vec<_>>(),
            [(1, 99), (2, 7)]
        );
        // Key 1 is written again before the others only after their turn.
        p.set(1, img(50));
        let batch = p.take(2);
        assert_eq!(batch.iter().map(|(k, _)| *k).collect::<Vec<_>>(), [3, 1]);
        assert!(p.is_empty());
        assert!(p.take(8).is_empty());
    }

    /// Without a deck the thread still stops at once when asked.
    #[test]
    fn waiting_for_a_deck_stops_on_demand() {
        let (tx, rx) = channel();
        let mut brightness = 10;
        tx.send(DeviceCommand::SetBrightness(30)).unwrap();
        tx.send(DeviceCommand::Stop).unwrap();
        let start = Instant::now();
        assert!(!wait(&rx, &mut brightness));
        assert_eq!(brightness, 30);
        assert!(start.elapsed() < POLL_INTERVAL);
        drop(tx);
        assert!(!wait(&rx, &mut brightness));
    }

    /// A deck that opens but fails its first command is tried again only after
    /// the wait, which serves the commands: a stop is not held up by a deck
    /// failing over and over, and no disconnection is reported for a deck that
    /// was never connected.
    #[test]
    fn unready_deck_waits_and_stops_on_demand() {
        let (etx, erx) = channel();
        let (tx, rx) = channel();
        let mut brightness = 10;
        tx.send(DeviceCommand::SetBrightness(40)).unwrap();
        tx.send(DeviceCommand::Stop).unwrap();
        let start = Instant::now();
        assert!(!after_session(
            Session::Unready("Hid".into()),
            &etx,
            &rx,
            &mut brightness
        ));
        assert!(start.elapsed() < POLL_INTERVAL);
        assert_eq!(brightness, 40);
        assert!(erx.try_recv().is_err());

        // Without a command, the retry comes after the whole interval.
        let (_keep, idle) = channel();
        let start = Instant::now();
        assert!(after_session(
            Session::Unready("Hid".into()),
            &etx,
            &idle,
            &mut brightness
        ));
        assert!(start.elapsed() >= POLL_INTERVAL);
        assert!(erx.try_recv().is_err());

        // A deck lost while in use is reported, and reconnected at once.
        let start = Instant::now();
        assert!(after_session(
            Session::Lost("Hid".into()),
            &etx,
            &idle,
            &mut brightness
        ));
        assert!(start.elapsed() < POLL_INTERVAL);
        assert_eq!(erx.try_recv(), Ok(DeviceEvent::Disconnected));
    }

    #[test]
    fn flatten_composes_onto_black() {
        let mut img = RgbaImage::new(2, 1);
        img.put_pixel(0, 0, image::Rgba([200, 100, 50, 255]));
        img.put_pixel(1, 0, image::Rgba([200, 100, 50, 0]));
        let f = flatten(&img);
        assert_eq!(f.get_pixel(0, 0).0, [200, 100, 50]);
        assert_eq!(f.get_pixel(1, 0).0, [0, 0, 0]);
    }
}
