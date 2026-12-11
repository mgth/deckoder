//! What the editor knows of the files of the profile: taken after it read or
//! wrote them, compared with the disk before each write and on each change
//! notification. A difference is a change made elsewhere, file by file:
//! scripts and icons included, whatever the profile model reads of them.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use deckoder_model::{LAYERS_DIR, SCRIPT_EXT};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    /// A text file of the profile (`.toml`, `.luau`), by content and
    /// permissions.
    Text(u64, u32),
    /// Another file (an icon…), or a text file that does not read, by size,
    /// modification time, inode and permissions.
    Other(u64, i64, i64, u64, u32),
    /// Neither file, directory nor link (a pipe…): never opened.
    Special(u64, u32),
    Link(PathBuf),
    Dir(u32),
}

/// The files of a profile directory, relative to it. Hidden entries (`.git`,
/// the editor's temporary files) and backups (`.bak`, `.bak.<n>`) are left
/// out: they are not the profile.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    files: BTreeMap<PathBuf, Entry>,
    /// Text and permissions of the layer generators, by layer name: what an
    /// undo needs to write one again after it went away.
    generators: BTreeMap<String, (Vec<u8>, u32)>,
    /// Text of the TOML files: the base the editor's version of a file in
    /// conflict is written onto, comments and unknown keys included.
    tomls: BTreeMap<PathBuf, String>,
}

impl Snapshot {
    /// Reads `dir`; a missing directory is an empty profile.
    pub fn scan(dir: &Path) -> Snapshot {
        let mut s = Snapshot::default();
        s.walk(dir, Path::new(""));
        s
    }

    fn walk(&mut self, root: &Path, rel: &Path) {
        let Ok(entries) = std::fs::read_dir(root.join(rel)) else {
            return;
        };
        for e in entries.flatten() {
            let name = e.file_name();
            let Some(n) = name.to_str() else { continue };
            if ignored(n) {
                continue;
            }
            let rel = rel.join(n);
            // Links are not followed: no loop.
            if matches!(self.read(root, &rel), Some(Entry::Dir(_))) {
                self.walk(root, &rel);
            }
        }
    }

    /// Reads the entry `rel` again, recording what it is now; `None` when it
    /// is gone, or not read.
    fn read(&mut self, root: &Path, rel: &Path) -> Option<Entry> {
        let path = root.join(rel);
        let n = rel.file_name()?.to_str()?;
        let entry = std::fs::symlink_metadata(&path).ok().map(|meta| {
            let mode = meta.permissions().mode() & 0o7777;
            let other = || {
                Entry::Other(
                    meta.len(),
                    meta.mtime(),
                    meta.mtime_nsec(),
                    meta.ino(),
                    mode,
                )
            };
            let kind = meta.file_type();
            if kind.is_symlink() {
                Entry::Link(std::fs::read_link(&path).unwrap_or_default())
            } else if kind.is_dir() {
                Entry::Dir(mode)
            } else if !kind.is_file() {
                Entry::Special(meta.ino(), mode)
            } else if is_text(n) {
                match read_file(&path) {
                    Some(bytes) => {
                        let mut h = std::collections::hash_map::DefaultHasher::new();
                        bytes.hash(&mut h);
                        if let Some(layer) = generator_layer(rel) {
                            self.generators
                                .insert(layer.to_owned(), (bytes, mode & 0o777));
                        } else if n.ends_with(".toml")
                            && let Ok(text) = String::from_utf8(bytes)
                        {
                            self.tomls.insert(rel.to_owned(), text);
                        }
                        Entry::Text(h.finish(), mode)
                    }
                    None => other(),
                }
            } else {
                other()
            }
        });
        if !matches!(entry, Some(Entry::Text(..))) {
            if let Some(layer) = generator_layer(rel) {
                self.generators.remove(layer);
            }
            self.tomls.remove(rel);
        }
        match &entry {
            Some(e) => self.files.insert(rel.to_owned(), e.clone()),
            None => self.files.remove(rel),
        };
        entry
    }

    /// Takes the paths the editor wrote, moved or removed as they are now,
    /// with their directories; nothing else: a change made elsewhere at the
    /// same time is still seen by [`Snapshot::diff`]. True if a file came or
    /// went: scripts that list the profile see something else.
    pub fn learn(&mut self, root: &Path, paths: &[PathBuf]) -> bool {
        let before: std::collections::BTreeSet<PathBuf> = self.files.keys().cloned().collect();
        for p in paths {
            let rel = p.strip_prefix(root).unwrap_or(p);
            if rel.is_absolute()
                || rel
                    .components()
                    .any(|c| c.as_os_str().to_str().is_none_or(ignored))
            {
                continue;
            }
            let mut at = PathBuf::new();
            for c in rel.components() {
                at.push(c);
                self.read(root, &at);
            }
        }
        self.files.keys().ne(before.iter())
    }

    /// The paths, relative to the profile, that differ between `self` and
    /// `now`: changed, added or gone.
    pub fn diff(&self, now: &Snapshot) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = self
            .files
            .iter()
            .filter(|(p, e)| now.files.get(*p) != Some(*e))
            .map(|(p, _)| p.clone())
            .collect();
        out.extend(
            now.files
                .keys()
                .filter(|p| !self.files.contains_key(*p))
                .cloned(),
        );
        out
    }

    /// Text and permissions of the generator of layer `name`, as known.
    pub fn generator(&self, name: &str) -> Option<&(Vec<u8>, u32)> {
        self.generators.get(name)
    }

    /// The text of the TOML file `rel` as known.
    pub fn toml(&self, rel: &Path) -> Option<&str> {
        self.tomls.get(rel).map(String::as_str)
    }

    /// The generators known, by layer name.
    pub fn generators(&self) -> &BTreeMap<String, (Vec<u8>, u32)> {
        &self.generators
    }
}

/// The bytes of `path`, found a regular file just before: read only if it
/// still is one once open.
fn read_file(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// Not part of the profile: hidden entries, backups, temporary files.
fn ignored(name: &str) -> bool {
    name.starts_with('.') || is_backup(name) || name.ends_with(".tmp")
}

/// `x.bak`, `x.bak.3`: a backup the editor keeps aside.
fn is_backup(name: &str) -> bool {
    if name.ends_with(".bak") {
        return true;
    }
    name.rsplit_once(".bak.")
        .is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn is_text(name: &str) -> bool {
    name.ends_with(".toml") || name.ends_with(&format!(".{SCRIPT_EXT}"))
}

/// The layer whose generator `rel` is (`layers/<name>.luau`).
fn generator_layer(rel: &Path) -> Option<&str> {
    let mut parts = rel.components();
    let dir = parts.next()?.as_os_str().to_str()?;
    let file = parts.next()?.as_os_str().to_str()?;
    if dir != LAYERS_DIR || parts.next().is_some() {
        return None;
    }
    file.strip_suffix(&format!(".{SCRIPT_EXT}"))
}

/// What a changed path of the profile is, for the editor.
#[derive(Debug, PartialEq, Eq)]
pub enum Changed<'a> {
    Settings,
    Layer(&'a str),
    Generator(&'a str),
    Script(&'a str),
    Other,
}

pub fn classify(rel: &Path) -> Changed<'_> {
    let Some(s) = rel.to_str() else {
        return Changed::Other;
    };
    if s == "deck.toml" {
        return Changed::Settings;
    }
    if let Some(name) = generator_layer(rel) {
        return Changed::Generator(name);
    }
    if let Some(f) = s.strip_prefix(&format!("{LAYERS_DIR}/"))
        && let Some(name) = f.strip_suffix(".toml")
        && !name.contains('/')
    {
        return Changed::Layer(name);
    }
    if let Some(f) = s.strip_prefix(&format!("{}/", deckoder_model::SCRIPTS_DIR))
        && let Some(name) = f.strip_suffix(&format!(".{SCRIPT_EXT}"))
        && !name.contains('/')
    {
        return Changed::Script(name);
    }
    Changed::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_sees_scripts_icons_and_removals_but_not_backups() {
        let tmp = tempfile::tempdir().unwrap();
        let p = |n: &str| tmp.path().join(n);
        std::fs::create_dir_all(p("layers")).unwrap();
        std::fs::create_dir_all(p("icons")).unwrap();
        std::fs::create_dir_all(p(".git")).unwrap();
        std::fs::write(p("deck.toml"), "stack = []\n").unwrap();
        std::fs::write(p("layers/Gen.luau"), "return {}\n").unwrap();
        std::fs::write(p("icons/a.png"), "png").unwrap();
        let before = Snapshot::scan(tmp.path());
        assert_eq!(before.generator("Gen").unwrap().0, b"return {}\n");

        // Backups, hidden files and temporaries are not the profile.
        std::fs::write(p("layers/Gen.luau.bak"), "x").unwrap();
        std::fs::write(p("layers/Main.toml.bak.2"), "x").unwrap();
        std::fs::write(p(".git/index"), "x").unwrap();
        std::fs::write(p("deck.toml.tmp"), "x").unwrap();
        assert!(before.diff(&Snapshot::scan(tmp.path())).is_empty());

        std::fs::write(p("layers/Gen.luau"), "return { fill = {} }\n").unwrap();
        std::fs::write(p("icons/b.png"), "png").unwrap();
        std::fs::remove_file(p("deck.toml")).unwrap();
        let mut d = before.diff(&Snapshot::scan(tmp.path()));
        d.sort();
        assert_eq!(
            d,
            [
                PathBuf::from("deck.toml"),
                "icons/b.png".into(),
                "layers/Gen.luau".into()
            ]
        );
    }

    #[test]
    fn learning_a_write_keeps_other_changes_visible() {
        let tmp = tempfile::tempdir().unwrap();
        let p = |n: &str| tmp.path().join(n);
        std::fs::write(p("deck.toml"), "stack = []\n").unwrap();
        let mut known = Snapshot::scan(tmp.path());
        // The editor writes a layer in a new directory; someone else changes
        // deck.toml meanwhile.
        std::fs::create_dir_all(p("layers")).unwrap();
        std::fs::write(p("layers/Gen.luau"), "return {}\n").unwrap();
        std::fs::write(p("deck.toml"), "stack = [\"Gen\"]\n").unwrap();
        known.learn(tmp.path(), &[p("layers/Gen.luau")]);
        assert_eq!(
            known.diff(&Snapshot::scan(tmp.path())),
            [PathBuf::from("deck.toml")]
        );
        assert!(known.generator("Gen").is_some());
        // A removal it made is learnt too.
        std::fs::remove_file(p("layers/Gen.luau")).unwrap();
        known.learn(tmp.path(), &[p("layers/Gen.luau")]);
        assert!(known.generator("Gen").is_none());
        assert_eq!(known.diff(&Snapshot::scan(tmp.path())).len(), 1);
    }

    #[test]
    fn pipes_permissions_and_depth() {
        let tmp = tempfile::tempdir().unwrap();
        let p = |n: &str| tmp.path().join(n);
        std::fs::create_dir_all(p("icons/a/b/c/d/e")).unwrap();
        std::fs::write(p("deck.toml"), "stack = []\n").unwrap();
        // A pipe named like a layer is never opened (it would block).
        std::fs::create_dir_all(p("layers")).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(p("layers/Tube.toml"))
            .status()
            .unwrap();
        assert!(status.success());
        let before = Snapshot::scan(tmp.path());
        // Permissions only.
        std::fs::set_permissions(p("deck.toml"), std::fs::Permissions::from_mode(0o600)).unwrap();
        // Deep below the profile.
        std::fs::write(p("icons/a/b/c/d/e/x.png"), "png").unwrap();
        let mut d = before.diff(&Snapshot::scan(tmp.path()));
        d.sort();
        assert_eq!(
            d,
            [PathBuf::from("deck.toml"), "icons/a/b/c/d/e/x.png".into()]
        );
    }

    #[test]
    fn classify_paths() {
        assert_eq!(classify(Path::new("deck.toml")), Changed::Settings);
        assert_eq!(
            classify(Path::new("layers/Main.toml")),
            Changed::Layer("Main")
        );
        assert_eq!(
            classify(Path::new("layers/Gen.luau")),
            Changed::Generator("Gen")
        );
        assert_eq!(
            classify(Path::new("scripts/horloge.luau")),
            Changed::Script("horloge")
        );
        assert_eq!(classify(Path::new("icons/a.png")), Changed::Other);
        assert!(is_backup("a.toml.bak.12") && !is_backup("a.bakery"));
    }
}
