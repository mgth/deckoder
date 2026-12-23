//! Sleep inhibitors: the programs that keep the computer from going to sleep,
//! as KDE's power management (PowerDevil) and systemd-logind report them.
//!
//! A program asks PowerDevil (video, audio, presentations, `org.freedesktop.
//! PowerManagement.Inhibit` or `org.freedesktop.ScreenSaver.Inhibit`), or takes
//! a `block` lock from logind (`systemd-inhibit --what=sleep`). Only `block`
//! locks count: a `delay` lock only holds the suspend back for a moment.
//!
//! Scripts may ask at every tick, and a service that does not answer must not
//! stall the deck: a thread of its own asks the bus every [`POLL`] while
//! someone keeps reading, and [`inhibitors`] returns its last answer at once.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use deckoder_model::SleepInhibitor;
use zbus::blocking::Connection;
use zbus::zvariant::OwnedValue;

/// How often the bus is asked while the state is read.
const POLL: Duration = Duration::from_secs(2);
/// Nobody read the state for this long: the thread stops asking.
const IDLE: Duration = Duration::from_secs(30);
/// Longest wait for one answer of the bus.
const TIMEOUT: Duration = Duration::from_secs(2);
/// The first reader waits this long at most for the first answer, so that a
/// key does not show « unknown » for a whole [`POLL`].
const FIRST_WAIT: Duration = Duration::from_millis(150);

const POWERDEVIL: &str = "org.kde.Solid.PowerManagement";
const POLICY_PATH: &str = "/org/kde/Solid/PowerManagement/PolicyAgent";
const POLICY_IFACE: &str = "org.kde.Solid.PowerManagement.PolicyAgent";
/// PowerDevil's `InterruptSession` policy: the inhibition prevents suspend.
const INTERRUPT_SESSION: u32 = 1;

const LOGIND: &str = "org.freedesktop.login1";
const LOGIND_PATH: &str = "/org/freedesktop/login1";
const LOGIND_IFACE: &str = "org.freedesktop.login1.Manager";

/// PowerDevil's `ActiveInhibitions`: `(what, app, reason, mode, policies)`.
type PolicyInhibition = (String, String, String, String, u32);
/// logind's `ListInhibitors`: `(what, who, why, mode, uid, pid)`.
type LogindInhibitor = (String, String, String, String, u32, u32);

#[derive(Default)]
struct Watch {
    /// The thread runs.
    started: bool,
    last_read: Option<Instant>,
    /// The last answer; `None` while unknown.
    value: Option<Vec<SleepInhibitor>>,
}

static WATCH: Mutex<Watch> = Mutex::new(Watch {
    started: false,
    last_read: None,
    value: None,
});
/// Told when an answer comes.
static ANSWERED: Condvar = Condvar::new();

/// The programs that keep the computer awake now, the first one first: empty
/// when sleep is allowed, `None` while unknown (no answer yet, no power
/// management on the bus).
pub fn inhibitors() -> Option<Vec<SleepInhibitor>> {
    let mut w = WATCH.lock().unwrap();
    w.last_read = Some(Instant::now());
    if !w.started {
        let spawned = std::thread::Builder::new()
            .name("veille".into())
            .spawn(follow);
        match spawned {
            Ok(_) => {
                w.started = true;
                w = ANSWERED
                    .wait_timeout_while(w, FIRST_WAIT, |w| w.value.is_none())
                    .unwrap()
                    .0;
            }
            Err(e) => tracing::error!("veille : {e}"),
        }
    }
    w.value.clone()
}

/// Asks the bus while the state is read, and keeps the answer for [`inhibitors`].
fn follow() {
    let mut buses = Buses::default();
    loop {
        let wanted = WATCH
            .lock()
            .unwrap()
            .last_read
            .is_some_and(|t| t.elapsed() < IDLE);
        if wanted {
            let value = buses.ask();
            WATCH.lock().unwrap().value = value;
            ANSWERED.notify_all();
        } else {
            // Stale once nobody follows it: the next reader waits for a fresh one.
            WATCH.lock().unwrap().value = None;
        }
        std::thread::sleep(POLL);
    }
}

/// Connections to the session and system buses, made again after a failure.
#[derive(Default)]
struct Buses {
    session: Option<Connection>,
    system: Option<Connection>,
}

impl Buses {
    /// Both sources together; `None` if neither answers.
    fn ask(&mut self) -> Option<Vec<SleepInhibitor>> {
        let kde = ask_with(&mut self.session, Bus::Session, powerdevil);
        let logind = ask_with(&mut self.system, Bus::System, logind);
        if kde.is_none() && logind.is_none() {
            return None;
        }
        Some(merge(kde.unwrap_or_default(), logind.unwrap_or_default()))
    }
}

#[derive(Clone, Copy)]
enum Bus {
    Session,
    System,
}

fn connect(bus: Bus) -> zbus::Result<Connection> {
    let b = match bus {
        Bus::Session => zbus::blocking::connection::Builder::session()?,
        Bus::System => zbus::blocking::connection::Builder::system()?,
    };
    b.method_timeout(TIMEOUT).build()
}

/// Runs `query` on the bus, connecting first if needed; a failed connection
/// is dropped so that the next poll makes a new one.
fn ask_with(
    conn: &mut Option<Connection>,
    bus: Bus,
    query: fn(&Connection) -> zbus::Result<Vec<SleepInhibitor>>,
) -> Option<Vec<SleepInhibitor>> {
    if conn.is_none() {
        match connect(bus) {
            Ok(c) => *conn = Some(c),
            Err(e) => {
                tracing::debug!("veille : bus injoignable ({e})");
                return None;
            }
        }
    }
    match query(conn.as_ref().expect("connected above")) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::debug!("veille : {e}");
            if matches!(e, zbus::Error::InputOutput(_)) {
                *conn = None;
            }
            None
        }
    }
}

/// PowerDevil's inhibitions that prevent suspend. Older Plasma versions only
/// have `ListInhibitions` (application → reason), without policies.
fn powerdevil(conn: &Connection) -> zbus::Result<Vec<SleepInhibitor>> {
    let active: zbus::Result<OwnedValue> = conn
        .call_method(
            Some(POWERDEVIL),
            POLICY_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(POLICY_IFACE, "ActiveInhibitions"),
        )
        .and_then(|r| r.body().deserialize());
    match active {
        Ok(v) => {
            let list = Vec::<PolicyInhibition>::try_from(v)?;
            Ok(from_powerdevil(list))
        }
        Err(zbus::Error::MethodError(..)) | Err(zbus::Error::FDO(_)) => {
            let list: Vec<(String, String)> = conn
                .call_method(
                    Some(POWERDEVIL),
                    POLICY_PATH,
                    Some(POLICY_IFACE),
                    "ListInhibitions",
                    &(),
                )
                .and_then(|r| r.body().deserialize())?;
            Ok(list
                .into_iter()
                .map(|(app, reason)| inhibitor(&app, &reason))
                .collect())
        }
        Err(e) => Err(e),
    }
}

fn logind(conn: &Connection) -> zbus::Result<Vec<SleepInhibitor>> {
    let list: Vec<LogindInhibitor> = conn
        .call_method(
            Some(LOGIND),
            LOGIND_PATH,
            Some(LOGIND_IFACE),
            "ListInhibitors",
            &(),
        )
        .and_then(|r| r.body().deserialize())?;
    Ok(from_logind(list))
}

/// The inhibitions whose policies include suspend, in PowerDevil's order.
fn from_powerdevil(list: Vec<PolicyInhibition>) -> Vec<SleepInhibitor> {
    list.into_iter()
        .filter(|(_, _, _, _, policies)| policies & INTERRUPT_SESSION != 0)
        .map(|(_, app, reason, _, _)| inhibitor(&app, &reason))
        .collect()
}

/// logind's `block` locks on sleep or on idle (which also stops the automatic
/// suspend).
fn from_logind(list: Vec<LogindInhibitor>) -> Vec<SleepInhibitor> {
    list.into_iter()
        .filter(|(what, _, _, mode, _, _)| {
            mode == "block" && what.split(':').any(|w| w == "sleep" || w == "idle")
        })
        .map(|(_, who, why, _, _, _)| inhibitor(&who, &why))
        .collect()
}

/// KDE's list first, then logind's, each program and reason once.
fn merge(kde: Vec<SleepInhibitor>, logind: Vec<SleepInhibitor>) -> Vec<SleepInhibitor> {
    let mut all: Vec<SleepInhibitor> = Vec::new();
    for i in kde.into_iter().chain(logind) {
        if !all.contains(&i) {
            all.push(i);
        }
    }
    all
}

/// A program path becomes its file name: `/usr/lib/claude-desktop/claude-desktop`
/// → `claude-desktop`.
fn inhibitor(app: &str, reason: &str) -> SleepInhibitor {
    let app = app.trim();
    let name = app.rsplit('/').find(|s| !s.is_empty()).unwrap_or(app);
    SleepInhibitor {
        app: if name.is_empty() {
            "?".into()
        } else {
            name.to_owned()
        },
        reason: reason.trim().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> String {
        v.to_owned()
    }

    #[test]
    fn powerdevil_keeps_what_prevents_suspend() {
        let list = vec![
            (
                s("sleep"),
                s("/usr/lib/claude-desktop/claude-desktop"),
                s("Electron"),
                s("block"),
                3,
            ),
            (
                s("idle"),
                s("firefox"),
                s("Lecture vidéo en cours"),
                s("block"),
                3,
            ),
            // Dims the screen only: sleep stays allowed.
            (s("idle"), s("kscreen"), s("Écran"), s("block"), 4),
        ];
        let got = from_powerdevil(list);
        assert_eq!(
            got,
            vec![
                SleepInhibitor {
                    app: s("claude-desktop"),
                    reason: s("Electron")
                },
                SleepInhibitor {
                    app: s("firefox"),
                    reason: s("Lecture vidéo en cours")
                },
            ]
        );
    }

    #[test]
    fn logind_keeps_block_locks_on_sleep_or_idle() {
        let list = vec![
            (
                s("sleep"),
                s("UPower"),
                s("Pause device polling"),
                s("delay"),
                0,
                1,
            ),
            (
                s("handle-power-key:handle-suspend-key"),
                s("PowerDevil"),
                s("KDE handles power events"),
                s("block"),
                1000,
                2,
            ),
            (
                s("shutdown:sleep"),
                s("caffeine"),
                s("Manuel"),
                s("block"),
                1000,
                3,
            ),
            (s("idle"), s("mpv"), s("Vidéo"), s("block"), 1000, 4),
        ];
        let apps: Vec<String> = from_logind(list).into_iter().map(|i| i.app).collect();
        assert_eq!(apps, ["caffeine", "mpv"]);
    }

    #[test]
    fn merge_keeps_order_without_duplicates() {
        let a = inhibitor("firefox", "Lecture");
        let b = inhibitor("/usr/bin/mpv", "Vidéo");
        let got = merge(
            vec![a.clone(), b.clone()],
            vec![b.clone(), inhibitor("x", "")],
        );
        assert_eq!(got, vec![a, b, inhibitor("x", "")]);
        assert_eq!(inhibitor("", "").app, "?");
        assert_eq!(inhibitor("/usr/bin/mpv/", "").app, "mpv");
    }

    /// Asks the real desktop: `cargo test -p deckoder-platform -- --ignored power`.
    #[test]
    #[ignore = "needs a desktop session"]
    fn live_desktop_answers() {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(list) = inhibitors() {
                println!("{list:#?}");
                return;
            }
            assert!(Instant::now() < deadline, "no answer from the bus");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
