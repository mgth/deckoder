//! Writing profile files back without losing what a person wrote in them.
//!
//! The new content is merged into the existing document: every entry whose value did
//! not change is kept as it was, comments and layout included. Changed entries are
//! replaced field by field, keeping the comments around them. Entries the model does
//! not read (unknown keys) are kept as they are: only what the model knows and no
//! longer sets is removed.

use std::io::Write;
use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item, Table, TableLike};

use crate::{DECK_FILE, DeckSettings, LAYERS_DIR, Layer, Profile};

/// Top-level tables merged entry by entry instead of being replaced as a whole.
/// Below them, every table is merged entry by entry.
const MERGED_TABLES: [&str; 5] = ["buttons", "groups", "style", "render", "keyboard"];
/// Button fields written as inline tables (`action = { type = … }`).
const INLINE_FIELDS: [&str; 3] = ["action", "active", "params"];

/// TOML text of `layer`, merged into `original` (the current file) if given.
pub fn layer_to_toml(layer: &Layer, original: Option<&str>) -> String {
    // What the model reads from the original: keys outside it are kept.
    let known = original
        .and_then(|o| toml::from_str::<Layer>(o).ok())
        .map(|l| layer_document(&l));
    merge_document(
        layer_document(layer),
        original,
        known.as_ref().map(|d| d.as_table() as &dyn TableLike),
        None,
    )
}

fn layer_document(layer: &Layer) -> DocumentMut {
    let fresh = toml::to_string(layer).expect("a layer always serialises");
    let mut fresh: DocumentMut = fresh.parse().expect("serialised TOML parses");
    if let Some(buttons) = fresh.get_mut("buttons").and_then(Item::as_table_mut) {
        for (_, button) in buttons.iter_mut() {
            if let Some(t) = button.as_table_mut() {
                inline_fields(t);
            }
        }
    }
    fresh
}

/// TOML text of `deck.toml`, merged into `original` if given.
pub fn settings_to_toml(settings: &DeckSettings, original: Option<&str>) -> String {
    let document = |s: &DeckSettings| -> DocumentMut {
        toml::to_string(s)
            .expect("settings always serialise")
            .parse()
            .expect("serialised TOML parses")
    };
    let defaults = document(&DeckSettings::default());
    let known = original
        .and_then(|o| toml::from_str::<DeckSettings>(o).ok())
        .map(|s| document(&s));
    merge_document(
        document(settings),
        original,
        known.as_ref().map(|d| d.as_table() as &dyn TableLike),
        Some(defaults.as_table()),
    )
}

impl Profile {
    pub fn layer_path(&self, name: &str) -> PathBuf {
        self.dir.join(LAYERS_DIR).join(format!("{name}.toml"))
    }

    pub fn settings_path(&self) -> PathBuf {
        self.dir.join(DECK_FILE)
    }

    /// Writes one layer file, keeping the comments of the current file.
    pub fn save_layer(&self, name: &str) -> std::io::Result<()> {
        let Some(layer) = self.layers.get(name).filter(|l| !l.generated) else {
            return Ok(());
        };
        let path = self.layer_path(name);
        let original = std::fs::read_to_string(&path).ok();
        std::fs::create_dir_all(path.parent().expect("layer path has a parent"))?;
        write_if_changed(
            &path,
            &layer_to_toml(layer, original.as_deref()),
            original.as_deref(),
        )
    }

    /// Writes `deck.toml`, keeping its comments.
    pub fn save_settings(&self) -> std::io::Result<()> {
        let path = self.settings_path();
        let original = std::fs::read_to_string(&path).ok();
        std::fs::create_dir_all(&self.dir)?;
        write_if_changed(
            &path,
            &settings_to_toml(&self.settings, original.as_deref()),
            original.as_deref(),
        )
    }
}

fn write_if_changed(path: &Path, text: &str, original: Option<&str>) -> std::io::Result<()> {
    if original == Some(text) {
        return Ok(());
    }
    write_atomic(path, text.as_bytes())
}

/// Replaces `path` with `data` so that a reader never sees half a file.
///
/// The data goes first to a new temporary file of the same directory, with a
/// unique name and readable by the owner only, so that two writers never share
/// it and a private file is never exposed while it is written. It then gets the
/// permissions of the file it replaces (or those of a new file) and takes its
/// place.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let permissions = match std::fs::metadata(path) {
        Ok(meta) => meta.permissions(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => new_file_permissions(),
        Err(e) => return Err(e),
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // Created exclusively (O_EXCL) with mode 0600; removed if anything fails.
    let mut tmp = tempfile::Builder::new()
        .prefix(&format!(".{name}."))
        .suffix(".tmp")
        .tempfile_in(dir)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.as_file().set_permissions(permissions)?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Permissions a file created by `open(2)` would get: 0666 less the umask.
fn new_file_permissions() -> std::fs::Permissions {
    use std::os::unix::fs::PermissionsExt;
    // Read rather than set and restore with umask(2), which is process-wide.
    let umask = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("Umask:"))
                .and_then(|v| u32::from_str_radix(v.trim(), 8).ok())
        })
        // Unknown umask: private.
        .unwrap_or(0o177);
    std::fs::Permissions::from_mode(0o666 & !umask)
}

fn inline_fields(button: &mut Table) {
    for key in INLINE_FIELDS {
        if let Some(item) = button.get_mut(key) {
            let taken = std::mem::take(item);
            *item = match taken.into_value() {
                Ok(mut v) => {
                    if let Some(t) = v.as_inline_table_mut() {
                        t.fmt();
                    }
                    Item::Value(v)
                }
                Err(i) => i,
            };
        }
    }
    button.fmt();
}

fn merge_document(
    fresh: DocumentMut,
    original: Option<&str>,
    known: Option<&dyn TableLike>,
    defaults: Option<&Table>,
) -> String {
    let Some(mut doc) = original.and_then(|o| o.parse::<DocumentMut>().ok()) else {
        return fresh.to_string();
    };
    merge_table(doc.as_table_mut(), fresh.as_table(), known, defaults, true);
    doc.to_string()
}

/// Makes `old` hold the entries of `fresh`, keeping untouched entries as they are.
///
/// `known` is what the model read from `old`: an entry of `old` that `fresh` lacks
/// is removed only if it is there (the model knew it and no longer sets it);
/// `None` when every entry is known. An entry absent from `old` whose value is the
/// default is not added: the file stays as short as its author wrote it.
fn merge_table(
    old: &mut dyn TableLike,
    fresh: &dyn TableLike,
    known: Option<&dyn TableLike>,
    defaults: Option<&Table>,
    top: bool,
) {
    let stale: Vec<String> = old
        .iter()
        .map(|(k, _)| k.to_owned())
        .filter(|k| !fresh.contains_key(k) && known.is_none_or(|kn| kn.contains_key(k)))
        .collect();
    for k in stale {
        old.remove(&k);
    }
    // Known entries absent from the model's view held only defaults or unknown keys.
    let nothing_known = Table::new();
    for (key, new) in fresh.iter() {
        match old.get_mut(key) {
            Some(cur) if same_value(key, cur, new) => {}
            Some(cur)
                if (!top || MERGED_TABLES.contains(&key))
                    && cur.is_table_like()
                    && new.is_table_like() =>
            {
                let known = known.map(|kn| {
                    kn.get(key)
                        .and_then(Item::as_table_like)
                        .unwrap_or(&nothing_known as &dyn TableLike)
                });
                let defaults = defaults.and_then(|d| d.get(key)).and_then(Item::as_table);
                merge_table(
                    cur.as_table_like_mut().expect("checked above"),
                    new.as_table_like().expect("checked above"),
                    known,
                    defaults,
                    false,
                );
            }
            Some(cur) => {
                let table_decor = cur.as_table().map(|t| t.decor().clone());
                let value_decor = cur.as_value().map(|v| v.decor().clone());
                *cur = new.clone();
                if let (Some(decor), Some(t)) = (table_decor, cur.as_table_mut()) {
                    *t.decor_mut() = decor;
                }
                // Keeps the spacing and the comment after the value.
                if let (Some(decor), Some(v)) = (value_decor, cur.as_value_mut()) {
                    *v.decor_mut() = decor;
                }
            }
            None => {
                let is_default = defaults
                    .and_then(|d| d.get(key))
                    .is_some_and(|d| same_value(key, d, new));
                if !is_default {
                    old.insert(key, new.clone());
                }
            }
        }
    }
}

/// Whether two items hold the same data, whatever their formatting.
fn same_value(key: &str, a: &Item, b: &Item) -> bool {
    fn data(key: &str, item: &Item) -> Option<toml::Value> {
        let mut doc = DocumentMut::new();
        doc.insert(key, item.clone());
        toml::from_str::<toml::Table>(&doc.to_string())
            .ok()?
            .remove(key)
    }
    let (a, b) = (data(key, a), data(key, b));
    a.is_some() && a == b
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, Appearance, Button, LayerOp, Pos};

    const ORIGINAL: &str = r##"# Ligne 2 : projets.
fill = ["2,1-2,8"]

# Le projet principal.
[buttons."2,1"]
text = "LBM"   # libellé
action = { type = "launch", program = "code", args = ["~/dev/lbm"] }

# À supprimer.
[buttons."2,2"]
text = "Old"
"##;

    fn layer(original: &str) -> Layer {
        toml::from_str(original).unwrap()
    }

    #[test]
    fn unchanged_layer_is_byte_identical() {
        let l = layer(ORIGINAL);
        assert_eq!(layer_to_toml(&l, Some(ORIGINAL)), ORIGINAL);
    }

    #[test]
    fn script_params_are_written_inline() {
        let mut l = Layer::default();
        let mut b = Button {
            script: Some("compteur".into()),
            ..Default::default()
        };
        b.params.insert("pas".into(), toml::Value::Integer(5));
        b.params
            .insert("titre".into(), toml::Value::String("Tasses".into()));
        l.buttons.insert(Pos::new(0, 0), b);
        let text = layer_to_toml(&l, None);
        assert!(
            text.contains(r#"params = { pas = 5, titre = "Tasses" }"#),
            "{text}"
        );
        let back: Layer = toml::from_str(&text).unwrap();
        assert_eq!(back.buttons, l.buttons);
    }

    #[test]
    fn edits_keep_comments_of_untouched_entries() {
        let mut l = layer(ORIGINAL);
        l.buttons.remove(&Pos::new(1, 1));
        l.buttons.insert(
            Pos::new(1, 2),
            Button {
                appearance: Appearance {
                    text: Some("Neuf".into()),
                    ..Default::default()
                },
                action: Some(Action::Layer {
                    op: LayerOp::Show,
                    layer: "Dev".into(),
                }),
                ..Default::default()
            },
        );
        let out = layer_to_toml(&l, Some(ORIGINAL));
        assert!(out.contains("# Ligne 2 : projets."), "{out}");
        assert!(out.contains("text = \"LBM\"   # libellé"), "{out}");
        assert!(
            !out.contains("Old") && !out.contains("À supprimer"),
            "{out}"
        );
        assert!(
            out.contains(r#"action = { type = "layer", op = "show", layer = "Dev" }"#),
            "action is written inline: {out}"
        );
        let back: Layer = toml::from_str(&out).unwrap();
        assert_eq!(back, l);
    }

    #[test]
    fn changed_button_keeps_its_leading_comment() {
        let mut l = layer(ORIGINAL);
        l.buttons.get_mut(&Pos::new(1, 0)).unwrap().appearance.text = Some("LittleBigMouse".into());
        let out = layer_to_toml(&l, Some(ORIGINAL));
        assert!(
            out.contains("# Le projet principal.\n[buttons.\"2,1\"]"),
            "{out}"
        );
        assert!(out.contains("LittleBigMouse"));
        assert_eq!(toml::from_str::<Layer>(&out).unwrap(), l);
    }

    #[test]
    fn new_file_without_original() {
        let mut l = Layer::default();
        l.fill.push("1,1-1,8".parse().unwrap());
        let out = layer_to_toml(&l, None);
        assert_eq!(toml::from_str::<Layer>(&out).unwrap(), l);
    }

    #[cfg(unix)]
    #[test]
    fn rewriting_a_file_keeps_its_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Secret.toml");
        std::fs::write(&path, "a = 1\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_if_changed(&path, "a = 2\n", Some("a = 1\n")).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a = 2\n");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// Scripts go through the same path: an executable or group-readable mode
    /// survives, a new file gets the umask's mode, and no temporary file is left.
    #[test]
    fn atomic_writes_keep_modes_and_leave_nothing_behind() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let script = dir.path().join("outil.luau");
        std::fs::write(&script, "return 1\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).unwrap();
        write_atomic(&script, b"return 2\n").unwrap();
        assert_eq!(std::fs::read(&script).unwrap(), b"return 2\n");
        assert_eq!(mode(&script), 0o750);

        let new = dir.path().join("Neuf.toml");
        write_atomic(&new, b"a = 1\n").unwrap();
        assert_eq!(mode(&new), new_file_permissions().mode() & 0o777);

        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
    }

    /// The temporary file is never a fixed name: a link planted where the old
    /// fixed name (`Secret.toml.tmp`) was is neither followed nor replaced.
    #[test]
    fn temporary_file_is_unique_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Secret.toml");
        std::fs::write(&path, "a = 1\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "intact").unwrap();
        std::os::unix::fs::symlink(&victim, path.with_extension("toml.tmp")).unwrap();
        write_if_changed(&path, "a = 2\n", Some("a = 1\n")).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "intact");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a = 2\n");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// Keys the model does not read, in the layer or in a button, survive a save,
    /// whether their button changed or not; known keys still go when unset.
    #[test]
    fn unknown_keys_are_kept() {
        let original = r##"extra = "calque"
fill = ["2,1-2,8"]

[buttons."2,1"]
text = "LBM"
note = "à garder"
action = { type = "launch", program = "code" }
active = { when = "Dev", bold = true, futur = 1 }

[buttons."2,2"]
text = "Autre"
couleur_future = "#ff0000"
"##;
        let mut l = layer(original);
        let b = l.buttons.get_mut(&Pos::new(1, 0)).unwrap();
        b.appearance.text = None;
        b.appearance.icon = Some("code".into());
        b.active.as_mut().unwrap().style.bold = None;
        let out = layer_to_toml(&l, Some(original));
        assert!(out.contains(r#"extra = "calque""#), "{out}");
        assert!(out.contains(r#"note = "à garder""#), "{out}");
        assert!(out.contains(r##"couleur_future = "#ff0000""##), "{out}");
        assert!(out.contains("futur = 1"), "{out}");
        assert!(!out.contains("LBM") && !out.contains("bold"), "{out}");
        assert!(out.contains(r#"icon = "code""#), "{out}");
        assert_eq!(toml::from_str::<Layer>(&out).unwrap(), l);
        // Saving again changes nothing.
        assert_eq!(layer_to_toml(&l, Some(&out)), out);
    }

    #[test]
    fn settings_keep_comments() {
        let original = "# Luminosité\nbrightness = 80\nstack = [\"Main\"]\n\n[groups]\n# menu\nmenu = [\"Dev\"]\n";
        let mut s: DeckSettings = toml::from_str(original).unwrap();
        s.brightness = 60;
        let out = settings_to_toml(&s, Some(original));
        assert!(out.contains("# Luminosité\nbrightness = 60"), "{out}");
        assert!(out.contains("# menu\nmenu = [\"Dev\"]"), "{out}");
        assert_eq!(toml::from_str::<DeckSettings>(&out).unwrap(), s);
    }

    /// Saving the example profile unchanged must not touch a single byte.
    #[test]
    fn example_profile_roundtrips_byte_for_byte() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/profile");
        let p = Profile::load(&dir).unwrap();
        let deck = std::fs::read_to_string(p.settings_path()).unwrap();
        assert_eq!(settings_to_toml(&p.settings, Some(&deck)), deck);
        for (name, layer) in p.layers.iter().filter(|(_, l)| !l.generated) {
            let text = std::fs::read_to_string(p.layer_path(name)).unwrap();
            assert_eq!(layer_to_toml(layer, Some(&text)), text, "layer {name}");
        }
    }
}
