//! Session lock: KWin's `org.freedesktop.ScreenSaver` reports when the screen
//! locker comes and goes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

use zbus::MatchRule;
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type;

const SERVICE: &str = "org.freedesktop.ScreenSaver";
const PATH: &str = "/ScreenSaver";
/// How often the lock state is asked again while it is unknown.
const RETRY: Duration = Duration::from_secs(2);

/// Returns the lock state now and sends every change to `tx`, from threads of
/// its own. Call it before anything can act on the desktop.
///
/// When the screen locker does not answer, the state is unknown: it is taken as
/// locked, so that nothing reaches a lock screen, and asked again until known.
/// Without any screen locker on the bus, the session cannot be locked.
pub fn watch_lock(tx: Sender<bool>) -> Result<bool, String> {
    let conn = Connection::session().map_err(|e| format!("bus de session : {e}"))?;
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(SERVICE)
        .and_then(|r| r.member("ActiveChanged"))
        .map_err(|e| e.to_string())?
        .build();
    // Subscribed before asking, so that no change falls in between.
    let iter = MessageIterator::for_match_rule(rule, &conn, None)
        .map_err(|e| format!("verrouillage : {e}"))?;
    // Set once a signal has told the state: a late answer is then stale.
    let signalled = Arc::new(AtomicBool::new(false));
    let locked = match get_active(&conn) {
        Ok(active) => active,
        Err(e) if no_locker(&e) => {
            tracing::info!("pas de verrouillage d'écran sur le bus de session ({e})");
            false
        }
        Err(e) => {
            tracing::warn!("état du verrouillage inconnu ({e}) : touches inactives en attendant");
            let (conn, tx, signalled) = (conn.clone(), tx.clone(), signalled.clone());
            std::thread::Builder::new()
                .name("verrouillage-état".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(RETRY);
                        if signalled.load(Ordering::SeqCst) {
                            return;
                        }
                        let state = match get_active(&conn) {
                            Ok(active) => active,
                            Err(e) if no_locker(&e) => false,
                            Err(_) => continue,
                        };
                        if !signalled.load(Ordering::SeqCst) {
                            let _ = tx.send(state);
                        }
                        return;
                    }
                })
                .map_err(|e| e.to_string())?;
            true
        }
    };
    std::thread::Builder::new()
        .name("verrouillage".into())
        .spawn(move || {
            let _conn = conn;
            for msg in iter.flatten() {
                if let Ok(locked) = msg.body().deserialize::<bool>() {
                    signalled.store(true, Ordering::SeqCst);
                    if tx.send(locked).is_err() {
                        break;
                    }
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(locked)
}

fn get_active(conn: &Connection) -> zbus::Result<bool> {
    conn.call_method(Some(SERVICE), PATH, Some(SERVICE), "GetActive", &())
        .and_then(|r| r.body().deserialize())
}

/// Whether the error says that no screen locker is on the bus.
fn no_locker(e: &zbus::Error) -> bool {
    const NAMES: [&str; 2] = [
        "org.freedesktop.DBus.Error.ServiceUnknown",
        "org.freedesktop.DBus.Error.NameHasNoOwner",
    ];
    match e {
        zbus::Error::MethodError(name, _, _) => NAMES.contains(&name.as_str()),
        zbus::Error::FDO(e) => matches!(
            **e,
            zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_)
        ),
        _ => false,
    }
}
