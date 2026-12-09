//! Session lock: KWin's `org.freedesktop.ScreenSaver` reports when the screen
//! locker comes and goes.

use std::sync::mpsc::Sender;

use zbus::MatchRule;
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type;

const SERVICE: &str = "org.freedesktop.ScreenSaver";
const PATH: &str = "/ScreenSaver";

/// Sends the lock state now, then at every change, from a thread of its own.
pub fn watch_lock(tx: Sender<bool>) -> Result<(), String> {
    let conn = Connection::session().map_err(|e| format!("bus de session : {e}"))?;
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(SERVICE)
        .and_then(|r| r.member("ActiveChanged"))
        .map_err(|e| e.to_string())?
        .build();
    let iter = MessageIterator::for_match_rule(rule, &conn, None)
        .map_err(|e| format!("verrouillage : {e}"))?;
    let active: bool = conn
        .call_method(Some(SERVICE), PATH, Some(SERVICE), "GetActive", &())
        .and_then(|r| r.body().deserialize())
        .unwrap_or(false);
    let _ = tx.send(active);
    std::thread::Builder::new()
        .name("verrouillage".into())
        .spawn(move || {
            let _conn = conn;
            for msg in iter.flatten() {
                if let Ok(locked) = msg.body().deserialize::<bool>()
                    && tx.send(locked).is_err()
                {
                    break;
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}
