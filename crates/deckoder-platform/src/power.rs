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

use crate::session::no_service;

/// How often the bus is asked while the state is read.
const POLL: Duration = Duration::from_secs(2);
/// Nobody read the state for this long: the thread stops asking.
const IDLE: Duration = Duration::from_secs(30);
/// Longest wait for one answer of the bus.
const TIMEOUT: Duration = Duration::from_secs(2);
/// The reader that starts the thread or wakes it up waits this long at most for
/// its answer, so that a key does not show « unknown » until its next reading.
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

/// The last answer of the bus, shared by the readers and the thread that asks.
struct Watch {
    state: Mutex<State>,
    /// Told when an answer comes, and when a reader wakes the thread up.
    changed: Condvar,
    poll: Duration,
    idle: Duration,
    first_wait: Duration,
}

struct State {
    /// The thread runs.
    started: bool,
    /// Nobody reads any more: the thread sleeps until a reader clears this.
    resting: bool,
    /// The thread has asked since it started or woke up.
    answered: bool,
    last_read: Option<Instant>,
    /// The last answer; `None` while unknown.
    value: Option<Vec<SleepInhibitor>>,
}

static WATCH: Watch = Watch::new(POLL, IDLE, FIRST_WAIT);

/// The programs that keep the computer awake now, the first one first: empty
/// when sleep is allowed, `None` while unknown (no answer yet, no power
/// management on the bus, or a service that fails while the others report
/// nothing).
pub fn inhibitors() -> Option<Vec<SleepInhibitor>> {
    WATCH.read(|| {
        let mut buses = Buses::default();
        move || buses.ask()
    })
}

impl Watch {
    const fn new(poll: Duration, idle: Duration, first_wait: Duration) -> Self {
        Self {
            state: Mutex::new(State {
                started: false,
                resting: false,
                answered: false,
                last_read: None,
                value: None,
            }),
            changed: Condvar::new(),
            poll,
            idle,
            first_wait,
        }
    }

    /// The last answer. Starts the thread, which asks with what `source` makes,
    /// or wakes it up, and then waits a moment for a fresh answer.
    fn read<A>(&'static self, source: impl FnOnce() -> A) -> Option<Vec<SleepInhibitor>>
    where
        A: FnMut() -> Option<Vec<SleepInhibitor>> + Send + 'static,
    {
        let mut s = self.state.lock().unwrap();
        s.last_read = Some(Instant::now());
        if !s.started {
            let ask = source();
            let spawned = std::thread::Builder::new()
                .name("veille".into())
                .spawn(move || self.follow(ask));
            if let Err(e) = spawned {
                tracing::error!("veille : {e}");
                return None;
            }
            s.started = true;
        } else if s.resting {
            s.resting = false;
            self.changed.notify_all();
        } else {
            return s.value.clone();
        }
        let (s, _) = self
            .changed
            .wait_timeout_while(s, self.first_wait, |s| !s.answered)
            .unwrap();
        s.value.clone()
    }

    /// Asks while the state is read, and keeps the answer for [`Self::read`].
    fn follow(&self, mut ask: impl FnMut() -> Option<Vec<SleepInhibitor>>) {
        loop {
            let mut s = self.state.lock().unwrap();
            if s.last_read.is_none_or(|t| t.elapsed() >= self.idle) {
                // Stale once nobody follows it: the next reader waits for a
                // fresh one.
                s.value = None;
                s.answered = false;
                s.resting = true;
                s = self.changed.wait_while(s, |s| s.resting).unwrap();
            }
            drop(s);
            let value = ask();
            let mut s = self.state.lock().unwrap();
            s.value = value;
            s.answered = true;
            drop(s);
            self.changed.notify_all();
            std::thread::sleep(self.poll);
        }
    }
}

/// What one source says.
#[derive(Debug)]
enum Answer {
    /// Its service is not on this desktop: it blocks nothing.
    Absent,
    /// It should have answered: what it blocks is unknown.
    Failed,
    Blocks(Vec<SleepInhibitor>),
}

/// Connections to the session and system buses, made again after a failure.
#[derive(Default)]
struct Buses {
    session: Option<Connection>,
    system: Option<Connection>,
}

impl Buses {
    /// Both sources together.
    fn ask(&mut self) -> Option<Vec<SleepInhibitor>> {
        combine(
            ask_with(&mut self.session, Bus::Session, powerdevil),
            ask_with(&mut self.system, Bus::System, logind),
        )
    }
}

/// What both sources say together. A program that blocks is always reported,
/// but sleep counts as allowed only if no source failed and one answered.
fn combine(kde: Answer, logind: Answer) -> Option<Vec<SleepInhibitor>> {
    let mut failed = false;
    let mut answered = false;
    let mut list = |a| match a {
        Answer::Absent => Vec::new(),
        Answer::Failed => {
            failed = true;
            Vec::new()
        }
        Answer::Blocks(l) => {
            answered = true;
            l
        }
    };
    let all = merge(list(kde), list(logind));
    (!all.is_empty() || (answered && !failed)).then_some(all)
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
) -> Answer {
    if conn.is_none() {
        match connect(bus) {
            Ok(c) => *conn = Some(c),
            Err(e) => {
                tracing::debug!("veille : bus injoignable ({e})");
                return Answer::Failed;
            }
        }
    }
    match query(conn.as_ref().expect("connected above")) {
        Ok(v) => Answer::Blocks(v),
        Err(e) if no_service(&e) => Answer::Absent,
        Err(e) => {
            tracing::debug!("veille : {e}");
            if matches!(e, zbus::Error::InputOutput(_)) {
                *conn = None;
            }
            Answer::Failed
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

/// A program and its reason, as a source reports them.
fn inhibitor(app: &str, reason: &str) -> SleepInhibitor {
    let name = program_name(app.trim());
    SleepInhibitor {
        app: if name.is_empty() {
            "?".into()
        } else {
            name.to_owned()
        },
        reason: reason.trim().to_owned(),
    }
}

/// The name to show for what a source calls the program. The path of an
/// executable becomes its file name: `/usr/lib/claude-desktop/claude-desktop`
/// → `claude-desktop`. Without `--who`, `systemd-inhibit` gives its whole
/// command line, unquoted: the path then ends at the first space that leaves
/// the name of a file, and the arguments go. When that cannot be told (a path
/// relative to a directory unknown here, a file not seen from here), and for
/// anything that is not a path, the text is kept as it is.
fn program_name(app: &str) -> &str {
    let absolute = app.starts_with('/');
    if !absolute && !app.starts_with("./") && !app.starts_with("../") {
        return app;
    }
    let path = if !app.contains(' ') {
        app
    } else {
        let file = app
            .match_indices(' ')
            .map(|(i, _)| &app[..i])
            .chain([app])
            .find(|p| absolute && std::path::Path::new(p).is_file());
        match file {
            Some(p) => p,
            None => return app,
        }
    };
    path.rsplit('/').find(|s| !s.is_empty()).unwrap_or(path)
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

    /// The arguments of a command line are not the program, whatever paths and
    /// addresses they hold.
    #[test]
    fn command_lines_and_labels_keep_the_program() {
        for (given, shown) in [
            ("rsync -a home/ /mnt/backup/", "rsync -a home/ /mnt/backup/"),
            ("/bin/sh -c true /mnt/backup/", "sh"),
            ("./sauver.sh", "sauver.sh"),
            // The program of a sandbox: not a file here.
            ("/absent/bin/lecteur", "lecteur"),
            // Where the path ends cannot be told.
            (
                "./My Tools/sauver /mnt/backup/",
                "./My Tools/sauver /mnt/backup/",
            ),
            ("../My Tools/sauver", "../My Tools/sauver"),
            (
                "/absent/My Tools/sauver /mnt/backup/",
                "/absent/My Tools/sauver /mnt/backup/",
            ),
            (
                "curl https://example.org/a/b",
                "curl https://example.org/a/b",
            ),
            ("Lecture audio/vidéo", "Lecture audio/vidéo"),
            ("firefox", "firefox"),
        ] {
            assert_eq!(inhibitor(given, "").app, shown, "{given}");
        }
        // An executable whose path has spaces, with and without arguments.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("My Tools");
        std::fs::create_dir(&dir).unwrap();
        for name in ["sauver", "mon app"] {
            let exe = dir.join(name);
            std::fs::write(&exe, "").unwrap();
            let exe = exe.to_str().unwrap();
            assert_eq!(inhibitor(exe, "").app, name);
            let line = format!("{exe} -v /mnt/backup/ {exe}");
            assert_eq!(inhibitor(&line, "").app, name);
        }
    }

    /// A source that fails never makes sleep look allowed, but does not hide
    /// what the other one blocks.
    #[test]
    fn failed_source_is_not_an_empty_one() {
        use Answer::{Absent, Blocks, Failed};
        let mpv = || vec![inhibitor("mpv", "Vidéo")];
        assert_eq!(combine(Failed, Blocks(vec![])), None);
        assert_eq!(combine(Blocks(vec![]), Failed), None);
        assert_eq!(combine(Failed, Absent), None);
        assert_eq!(combine(Absent, Absent), None);
        assert_eq!(combine(Failed, Blocks(mpv())), Some(mpv()));
        assert_eq!(combine(Blocks(mpv()), Failed), Some(mpv()));
        assert_eq!(combine(Absent, Blocks(vec![])), Some(vec![]));
        assert_eq!(combine(Blocks(vec![]), Absent), Some(vec![]));
        assert_eq!(combine(Blocks(vec![]), Blocks(vec![])), Some(vec![]));
    }

    /// Readings further apart than the idle delay wake the thread up, and get
    /// a fresh answer each time.
    #[test]
    fn rare_readings_get_a_fresh_answer() {
        let ms = Duration::from_millis;
        // A long first wait: a loaded machine must not fail the test.
        let watch: &'static Watch =
            Box::leak(Box::new(Watch::new(ms(5), ms(20), Duration::from_secs(10))));
        let mut last = 0;
        for _ in 0..3 {
            let got = watch.read(|| {
                let mut n = 0;
                move || {
                    n += 1;
                    Some(vec![inhibitor("mpv", &n.to_string())])
                }
            });
            let n: u32 = got.expect("an answer")[0].reason.parse().unwrap();
            assert!(n > last, "answer {n} after {last}");
            last = n;
            // Until the thread rests.
            let deadline = Instant::now() + Duration::from_secs(10);
            while !watch.state.lock().unwrap().resting {
                assert!(Instant::now() < deadline, "the thread never rests");
                std::thread::sleep(ms(5));
            }
        }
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
