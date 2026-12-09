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

/// Starts the device thread. Events go to `events`.
pub fn spawn(events: Sender<DeviceEvent>) -> DeviceHandle {
    let (tx, rx) = channel();
    let thread = std::thread::Builder::new()
        .name("deckoder-device".into())
        .spawn(move || run(events, rx))
        .expect("spawn device thread");
    DeviceHandle {
        commands: tx,
        thread: Some(thread),
    }
}

fn run(events: Sender<DeviceEvent>, commands: Receiver<DeviceCommand>) {
    let mut brightness = 80u8;
    let mut hid = match elgato_streamdeck::new_hidapi() {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("hidapi indisponible : {e}");
            return;
        }
    };
    let mut warned_absent = false;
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
            match commands.recv_timeout(POLL_INTERVAL) {
                Ok(DeviceCommand::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(DeviceCommand::SetBrightness(b)) => brightness = b,
                Ok(DeviceCommand::SetImage(..)) | Err(RecvTimeoutError::Timeout) => {}
            }
            continue;
        };
        warned_absent = false;
        let deck = match StreamDeck::connect(&hid, kind, &serial) {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("connexion au Stream Deck {serial} impossible : {e:?}");
                std::thread::sleep(POLL_INTERVAL);
                continue;
            }
        };
        match drive(&deck, kind, &serial, &events, &commands, &mut brightness) {
            Session::Stop => {
                let _ = deck.clear_all_button_images().and_then(|_| deck.flush());
                return;
            }
            Session::Lost(reason) => {
                tracing::warn!("Stream Deck déconnecté : {reason}");
                if events.send(DeviceEvent::Disconnected).is_err() {
                    return;
                }
            }
        }
    }
}

enum Session {
    Stop,
    Lost(String),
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
        return Session::Lost(format!("{e:?}"));
    }
    if events.send(DeviceEvent::Connected(info)).is_err() {
        return Session::Stop;
    }
    let mut pressed = vec![false; kind.key_count() as usize];
    let mut last_flush = Instant::now();
    loop {
        // Commands first, so that a burst of images is flushed in one go.
        let mut dirty = false;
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
                Ok(DeviceCommand::SetImage(key, img)) => {
                    if key as usize >= pressed.len() {
                        continue;
                    }
                    if let Err(e) =
                        deck.set_button_image(key, DynamicImage::ImageRgb8(flatten(&img)))
                    {
                        return Session::Lost(format!("{e:?}"));
                    }
                    dirty = true;
                }
            }
        }
        if dirty || last_flush.elapsed() > Duration::from_millis(500) {
            if let Err(e) = deck.flush() {
                return Session::Lost(format!("{e:?}"));
            }
            last_flush = Instant::now();
        }

        match deck.read_input(Some(READ_TIMEOUT)) {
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
    fn flatten_composes_onto_black() {
        let mut img = RgbaImage::new(2, 1);
        img.put_pixel(0, 0, image::Rgba([200, 100, 50, 255]));
        img.put_pixel(1, 0, image::Rgba([200, 100, 50, 0]));
        let f = flatten(&img);
        assert_eq!(f.get_pixel(0, 0).0, [200, 100, 50]);
        assert_eq!(f.get_pixel(1, 0).0, [0, 0, 0]);
    }
}
