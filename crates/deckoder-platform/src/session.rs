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
/// When the state cannot be known (no session bus yet, no subscription, the
/// screen locker does not answer), it is taken as locked, so that nothing
/// reaches a lock screen, and asked again until known. Without any screen
/// locker on the bus, the session cannot be locked.
pub fn watch_lock(tx: Sender<bool>) -> bool {
    watch_with(tx, connect)
}

/// [`watch_lock`] with the connection made by `connect`.
fn watch_with<C>(tx: Sender<bool>, connect: C) -> bool
where
    C: Fn() -> Result<(Connection, MessageIterator), String> + Send + 'static,
{
    match connect() {
        Ok((conn, iter)) => follow(conn, iter, tx, false),
        Err(e) => {
            tracing::warn!("{e} : état du verrouillage inconnu, touches inactives en attendant");
            let retry = std::thread::Builder::new()
                .name("verrouillage-bus".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(RETRY);
                        if let Ok((conn, iter)) = connect() {
                            follow(conn, iter, tx, true);
                            return;
                        }
                    }
                });
            if let Err(e) = retry {
                tracing::error!("verrouillage : {e} ; touches inactives");
            }
            true
        }
    }
}

/// Connects to the session bus and subscribes to the lock signal.
fn connect() -> Result<(Connection, MessageIterator), String> {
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
    Ok((conn, iter))
}

/// Asks the lock state and follows its changes; `send` also sends that first
/// state to `tx`, before any change.
fn follow(conn: Connection, iter: MessageIterator, tx: Sender<bool>, send: bool) -> bool {
    // Set once a signal has told the state: a late answer is then stale.
    let signalled = Arc::new(AtomicBool::new(false));
    let locked = match get_active(&conn) {
        Ok(active) => active,
        Err(e) if no_service(&e) => {
            tracing::info!("pas de verrouillage d'écran sur le bus de session ({e})");
            false
        }
        Err(e) => {
            tracing::warn!("état du verrouillage inconnu ({e}) : touches inactives en attendant");
            let (conn, tx, signalled) = (conn.clone(), tx.clone(), signalled.clone());
            let retry = std::thread::Builder::new()
                .name("verrouillage-état".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(RETRY);
                        if signalled.load(Ordering::SeqCst) {
                            return;
                        }
                        let state = match get_active(&conn) {
                            Ok(active) => active,
                            Err(e) if no_service(&e) => false,
                            Err(_) => continue,
                        };
                        if !signalled.load(Ordering::SeqCst) {
                            let _ = tx.send(state);
                        }
                        return;
                    }
                });
            if let Err(e) = retry {
                tracing::error!("verrouillage : {e} ; touches inactives");
            }
            true
        }
    };
    if send {
        let _ = tx.send(locked);
    }
    let watcher = std::thread::Builder::new()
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
        });
    if let Err(e) = watcher {
        // Changes would go unseen: the keys stay inactive.
        tracing::error!("verrouillage : {e} ; touches inactives");
        return true;
    }
    locked
}

fn get_active(conn: &Connection) -> zbus::Result<bool> {
    conn.call_method(Some(SERVICE), PATH, Some(SERVICE), "GetActive", &())
        .and_then(|r| r.body().deserialize())
}

/// Whether the error says that the service called is not on the bus.
pub(crate) fn no_service(e: &zbus::Error) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Without a session bus the state is unknown: locked, and asked again
    /// rather than taken as unlocked.
    #[test]
    fn unreachable_bus_counts_as_locked() {
        let (tx, rx) = std::sync::mpsc::channel();
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = attempts.clone();
        let locked = watch_with(tx, move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Err("bus de session : absent".into())
        });
        assert!(locked);
        // Nothing claims an unlocked session meanwhile.
        assert!(rx.recv_timeout(RETRY + RETRY / 2).is_err());
        assert!(attempts.load(Ordering::SeqCst) >= 2, "asked again");
    }
}
