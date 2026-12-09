//! Secrets in the desktop's keyring (KWallet, or any Secret Service), so that
//! API tokens and passwords stay out of the profile's files.
//!
//! A Deckoder secret is an item of the default collection with the attributes
//! `application = deckoder` and `deckoder-secret = <name>`; the profile holds
//! only the name. The values cross the session bus in a `plain` session: the bus
//! is the user's own, and any program of the user may ask the keyring anyway.
//! The keyring encrypts them at rest.

use std::collections::HashMap;

use zbus::MatchRule;
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

const SERVICE: &str = "org.freedesktop.secrets";
const PATH: &str = "/org/freedesktop/secrets";
const IFACE: &str = "org.freedesktop.Secret.Service";
const APP: (&str, &str) = ("application", "deckoder");
const NAME_ATTR: &str = "deckoder-secret";

/// `(session, parameters, value, content type)`, as the Secret Service sends it.
type Secret = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);

struct Keyring {
    conn: Connection,
    session: OwnedObjectPath,
}

impl Keyring {
    fn open() -> Result<Keyring, String> {
        let conn = Connection::session().map_err(|e| format!("bus de session : {e}"))?;
        let (_, session): (OwnedValue, OwnedObjectPath) = conn
            .call_method(
                Some(SERVICE),
                PATH,
                Some(IFACE),
                "OpenSession",
                &("plain", Value::from("")),
            )
            .and_then(|r| r.body().deserialize())
            .map_err(|e| format!("trousseau injoignable : {e}"))?;
        Ok(Keyring { conn, session })
    }

    fn call<B, R>(&self, path: &str, iface: &str, method: &str, body: &B) -> Result<R, String>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
        R: for<'d> serde::Deserialize<'d> + zbus::zvariant::Type,
    {
        self.conn
            .call_method(Some(SERVICE), path, Some(iface), method, body)
            .and_then(|r| r.body().deserialize())
            .map_err(|e| format!("trousseau : {e}"))
    }

    /// The items holding Deckoder secrets: all of them, or the one named.
    fn search(
        &self,
        name: Option<&str>,
    ) -> Result<(Vec<OwnedObjectPath>, Vec<OwnedObjectPath>), String> {
        let mut attrs = HashMap::from([APP]);
        if let Some(n) = name {
            attrs.insert(NAME_ATTR, n);
        }
        self.call(PATH, IFACE, "SearchItems", &attrs)
    }

    fn attributes(&self, item: &ObjectPath) -> Result<HashMap<String, String>, String> {
        let v: OwnedValue = self.call(
            item.as_str(),
            "org.freedesktop.DBus.Properties",
            "Get",
            &("org.freedesktop.Secret.Item", "Attributes"),
        )?;
        HashMap::try_from(v).map_err(|e| format!("trousseau : {e}"))
    }

    /// Unlocks `objects`, asking the user if the keyring wants to.
    fn unlock(&self, objects: &[OwnedObjectPath]) -> Result<(), String> {
        let (_, prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) =
            self.call(PATH, IFACE, "Unlock", &objects)?;
        self.prompt(&prompt)
    }

    /// Runs a prompt of the keyring (`/` when there is none) and waits for it.
    fn prompt(&self, prompt: &ObjectPath) -> Result<(), String> {
        if prompt.as_str() == "/" {
            return Ok(());
        }
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .interface("org.freedesktop.Secret.Prompt")
            .and_then(|r| r.member("Completed"))
            .and_then(|r| r.path(prompt.clone()))
            .map_err(|e| format!("trousseau : {e}"))?
            .build();
        let mut signals = MessageIterator::for_match_rule(rule, &self.conn, Some(1))
            .map_err(|e| format!("trousseau : {e}"))?;
        let () = self.call(
            prompt.as_str(),
            "org.freedesktop.Secret.Prompt",
            "Prompt",
            &"",
        )?;
        let msg = signals
            .next()
            .ok_or("trousseau : demande interrompue")?
            .map_err(|e| format!("trousseau : {e}"))?;
        let (dismissed, _): (bool, OwnedValue) = msg
            .body()
            .deserialize()
            .map_err(|e| format!("trousseau : {e}"))?;
        if dismissed {
            Err("trousseau : demande annulée".into())
        } else {
            Ok(())
        }
    }
}

/// The value of the secret `name`, or `None` if the keyring has none. Never asks
/// the user: a locked keyring is an error.
pub fn get(name: &str) -> Result<Option<String>, String> {
    let k = Keyring::open()?;
    let (unlocked, locked) = k.search(Some(name))?;
    let Some(item) = unlocked.first() else {
        return if locked.is_empty() {
            Ok(None)
        } else {
            Err("trousseau verrouillé".into())
        };
    };
    let secret: Secret = k.call(
        item.as_str(),
        "org.freedesktop.Secret.Item",
        "GetSecret",
        &k.session,
    )?;
    String::from_utf8(secret.2)
        .map(Some)
        .map_err(|_| format!("le secret « {name} » n'est pas du texte"))
}

/// Stores `value` as the secret `name`, replacing it; unlocks the keyring first,
/// which may ask the user.
pub fn set(name: &str, value: &str) -> Result<(), String> {
    let k = Keyring::open()?;
    let collection: OwnedObjectPath = k.call(PATH, IFACE, "ReadAlias", &"default")?;
    if collection.as_str() == "/" {
        return Err("le trousseau n'a pas de portefeuille par défaut".into());
    }
    k.unlock(std::slice::from_ref(&collection))?;
    let attrs = HashMap::from([APP, (NAME_ATTR, name)]);
    let label = format!("Deckoder : {name}");
    let props: HashMap<&str, Value> = HashMap::from([
        (
            "org.freedesktop.Secret.Item.Label",
            Value::from(label.as_str()),
        ),
        ("org.freedesktop.Secret.Item.Attributes", Value::from(attrs)),
    ]);
    let secret = (
        k.session.clone(),
        Vec::<u8>::new(),
        value.as_bytes().to_vec(),
        "text/plain",
    );
    let (_, prompt): (OwnedObjectPath, OwnedObjectPath) = k.call(
        collection.as_str(),
        "org.freedesktop.Secret.Collection",
        "CreateItem",
        &(props, secret, true),
    )?;
    k.prompt(&prompt)
}

/// Removes the secret `name`, if there is one.
pub fn delete(name: &str) -> Result<(), String> {
    let k = Keyring::open()?;
    let (unlocked, locked) = k.search(Some(name))?;
    k.unlock(&locked)?;
    for item in unlocked.iter().chain(&locked) {
        let prompt: OwnedObjectPath =
            k.call(item.as_str(), "org.freedesktop.Secret.Item", "Delete", &())?;
        k.prompt(&prompt)?;
    }
    Ok(())
}

/// The names of the Deckoder secrets in the keyring, sorted.
pub fn names() -> Result<Vec<String>, String> {
    let k = Keyring::open()?;
    let (unlocked, locked) = k.search(None)?;
    let mut names: Vec<String> = unlocked
        .iter()
        .chain(&locked)
        .filter_map(|i| k.attributes(i).ok()?.remove(NAME_ATTR))
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Against the real keyring: `cargo test -p deckoder-platform -- --ignored keyring`.
    #[test]
    #[ignore = "writes to the desktop's keyring"]
    fn keyring_stores_reads_and_removes_a_secret() {
        let name = format!("test-{}", std::process::id());
        assert_eq!(get(&name), Ok(None));
        set(&name, "valeur 1").unwrap();
        set(&name, "valeur 2").unwrap();
        assert_eq!(get(&name), Ok(Some("valeur 2".into())));
        assert!(names().unwrap().contains(&name));
        delete(&name).unwrap();
        assert_eq!(get(&name), Ok(None));
    }
}
