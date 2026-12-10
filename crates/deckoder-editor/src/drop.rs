//! Turning files dropped on a key into buttons or icons, and argument lists.

use std::path::{Path, PathBuf};

use deckoder_model::{
    Action, Appearance, Button, LaunchMode, SCRIPT_EXT, SCRIPTS_DIR, valid_layer_name,
};

const IMAGE_EXTENSIONS: [&str; 5] = ["svg", "svgz", "png", "jpg", "jpeg"];
pub const ICONS_DIR: &str = "icons";

/// What a dropped file becomes.
#[derive(Debug, PartialEq)]
pub enum Dropped {
    /// A whole new button (a `.desktop` file, a program, any other file).
    Button(Box<Button>),
    /// An image: the icon of the key it was dropped on, as written in the profile.
    Icon(String),
    /// A Luau script, now in `scripts/`: the script of the key it was dropped on.
    Script(String),
}

pub fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| IMAGE_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

pub fn interpret(path: &Path, profile_dir: &Path) -> Result<Dropped, String> {
    if is_image(path) {
        return import_icon(path, profile_dir).map(Dropped::Icon);
    }
    if path.extension().is_some_and(|e| e == SCRIPT_EXT) {
        return import_script(path, profile_dir).map(Dropped::Script);
    }
    if path.extension().is_some_and(|e| e == "desktop") {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        return desktop_button(&text)
            .ok_or_else(|| format!("{} : pas de ligne Exec", path.display()));
    }
    let display = path.to_string_lossy().into_owned();
    let action = if is_executable(path) {
        Action::Launch {
            program: display,
            args: vec![],
            mode: LaunchMode::Single,
            working_dir: None,
        }
    } else {
        Action::Open {
            target: display,
            browser: vec![],
        }
    };
    Ok(Dropped::Button(Box::new(Button {
        appearance: Appearance {
            text: path.file_name().map(|n| n.to_string_lossy().into_owned()),
            ..Default::default()
        },
        action: Some(action),
        ..Default::default()
    })))
}

/// Copies a script into `scripts/` unless it is already there; returns its name.
/// A different script of the same name is not overwritten: the copy gets a suffix.
/// No symbolic link is followed or written through (see `code::confined`).
pub fn import_script(path: &Path, profile_dir: &Path) -> Result<String, String> {
    let (src, mode) = read_source(path)?;
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("nom de fichier illisible")?;
    if !valid_layer_name(stem) {
        return Err(format!("nom de script invalide : « {stem} »"));
    }
    let dir = profile_dir.join(SCRIPTS_DIR);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut name = stem.to_owned();
    let mut n = 2;
    loop {
        let dest = dir.join(format!("{name}.{SCRIPT_EXT}"));
        crate::code::confined(profile_dir, &dest)
            .map_err(|e| format!("{} : {e}", dest.display()))?;
        match std::fs::read(&dest) {
            Ok(existing) if existing == src => return Ok(name),
            Ok(_) => {
                name = format!("{stem}-{n}");
                n += 1;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                write_new(&dest, &src, mode)?;
                return Ok(name);
            }
            Err(e) => return Err(format!("{} : {e}", dest.display())),
        }
    }
}

/// The content of a file to copy, and its permission bits.
fn read_source(path: &Path) -> Result<(Vec<u8>, u32), String> {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    let mut file = std::fs::File::open(path).map_err(|e| format!("{} : {e}", path.display()))?;
    let mode = file
        .metadata()
        .map_err(|e| format!("{} : {e}", path.display()))?
        .permissions()
        .mode()
        & 0o777;
    let mut data = Vec::new();
    file.read_to_end(&mut data)
        .map_err(|e| format!("{} : {e}", path.display()))?;
    Ok((data, mode))
}

/// Creates `dest` with `data`; never through a symbolic link, never over a
/// file. It is created with no more permissions than `mode`, those of the file
/// it copies (the umask may remove more): a private file stays private.
fn write_new(dest: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(dest)
        .and_then(|mut f| f.write_all(data))
        .map_err(|e| format!("{} : {e}", dest.display()))
}

/// Path an icon is written with: relative to the profile when it is inside it,
/// otherwise copied into its `icons/` directory first.
pub fn import_icon(path: &Path, profile_dir: &Path) -> Result<String, String> {
    let dir = profile_dir
        .canonicalize()
        .unwrap_or_else(|_| profile_dir.to_path_buf());
    let src = path
        .canonicalize()
        .map_err(|e| format!("{} : {e}", path.display()))?;
    if let Ok(rel) = src.strip_prefix(&dir) {
        return Ok(rel.to_string_lossy().into_owned());
    }
    let name = src.file_name().ok_or("fichier sans nom")?;
    let icons = dir.join(ICONS_DIR);
    std::fs::create_dir_all(&icons).map_err(|e| e.to_string())?;
    let mut dest: PathBuf = icons.join(name);
    let mut n = 2;
    let (data, mode) = read_source(&src)?;
    loop {
        crate::code::confined(&dir, &dest).map_err(|e| format!("{} : {e}", dest.display()))?;
        match std::fs::read(&dest) {
            Ok(existing) if existing == data => break,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                write_new(&dest, &data, mode)?;
                break;
            }
            Err(e) => return Err(format!("{} : {e}", dest.display())),
        }
        let stem = Path::new(name)
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy();
        let ext = Path::new(name)
            .extension()
            .unwrap_or_default()
            .to_string_lossy();
        dest = icons.join(format!("{stem}-{n}.{ext}"));
        n += 1;
    }
    Ok(dest
        .strip_prefix(&dir)
        .unwrap_or(&dest)
        .to_string_lossy()
        .into_owned())
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// A launcher from a desktop entry: its program, arguments (without `%u`-style
/// field codes) and icon.
pub fn desktop_button(text: &str) -> Option<Dropped> {
    let mut in_entry = false;
    let (mut exec, mut icon) = (None, None);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
        } else if in_entry {
            if let Some(v) = line.strip_prefix("Exec=") {
                exec.get_or_insert(v.to_owned());
            } else if let Some(v) = line.strip_prefix("Icon=") {
                icon.get_or_insert(v.to_owned());
            }
        }
    }
    let mut words: Vec<String> = split_args(&exec?)
        .into_iter()
        .filter(|w| !(w.len() == 2 && w.starts_with('%')))
        .collect();
    // `env VAR=value program …`: keep the program.
    while words
        .first()
        .is_some_and(|w| w == "env" || (w.contains('=') && !w.starts_with('/')))
    {
        words.remove(0);
    }
    if words.is_empty() {
        return None;
    }
    let program = words.remove(0);
    Some(Dropped::Button(Box::new(Button {
        appearance: Appearance {
            icon,
            ..Default::default()
        },
        action: Some(Action::Launch {
            program,
            args: words,
            mode: LaunchMode::Single,
            working_dir: None,
        }),
        ..Default::default()
    })))
}

/// Splits a command line into words: spaces separate, double quotes group, `\`
/// escapes the next character.
pub fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut quoted = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                    in_word = true;
                }
            }
            '"' => {
                quoted = !quoted;
                in_word = true;
            }
            c if c.is_whitespace() && !quoted => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

/// Inverse of [`split_args`].
pub fn join_args(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.is_empty() || a.contains(|c: char| c.is_whitespace() || c == '"' || c == '\\') {
                format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_roundtrip() {
        let args = vec![
            "-P".to_string(),
            "mon profil".into(),
            "a\"b".into(),
            "".into(),
        ];
        assert_eq!(split_args(&join_args(&args)), args);
        assert_eq!(split_args("  a  \"b c\" d\\ e "), vec!["a", "b c", "d e"]);
    }

    #[test]
    fn desktop_entry_becomes_launcher() {
        let text = "[Desktop Entry]\nName=Dolphin\nExec=env QT_QPA_PLATFORM=xcb dolphin %u\nIcon=org.kde.dolphin\n";
        let Some(Dropped::Button(b)) = desktop_button(text) else {
            panic!()
        };
        assert_eq!(b.appearance.icon.as_deref(), Some("org.kde.dolphin"));
        assert_eq!(
            b.action,
            Some(Action::Launch {
                program: "dolphin".into(),
                args: vec![],
                mode: LaunchMode::Single,
                working_dir: None
            })
        );
    }

    #[test]
    fn images_are_copied_into_the_profile() {
        let profile = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let svg = outside.path().join("logo.svg");
        std::fs::write(&svg, "<svg/>").unwrap();
        assert_eq!(
            interpret(&svg, profile.path()).unwrap(),
            Dropped::Icon("icons/logo.svg".into())
        );
        assert!(profile.path().join("icons/logo.svg").exists());
        // Already inside: referenced where it is, not copied again.
        let inside = profile.path().join("icons/logo.svg");
        assert_eq!(
            import_icon(&inside, profile.path()).unwrap(),
            "icons/logo.svg"
        );
        // Same name, other content: a new name.
        std::fs::write(&svg, "<svg></svg>").unwrap();
        assert_eq!(
            import_icon(&svg, profile.path()).unwrap(),
            "icons/logo-2.svg"
        );
    }

    /// A copied script or image gets no more permissions than its source,
    /// whatever the umask allows.
    #[test]
    fn copies_keep_the_permissions_of_their_source() {
        use std::os::unix::fs::PermissionsExt;
        let profile = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        for src_mode in [0o600, 0o640] {
            let script = outside.path().join(format!("privé{src_mode:o}.luau"));
            let svg = outside.path().join(format!("privé{src_mode:o}.svg"));
            for f in [&script, &svg] {
                std::fs::write(f, "return {}\n").unwrap();
                std::fs::set_permissions(f, std::fs::Permissions::from_mode(src_mode)).unwrap();
            }
            let name = import_script(&script, profile.path()).unwrap();
            let copy = profile.path().join(format!("scripts/{name}.luau"));
            assert_eq!(mode(&copy) & !src_mode, 0, "{:o}", mode(&copy));
            let icon = import_icon(&svg, profile.path()).unwrap();
            let copy = profile.path().join(icon);
            assert_eq!(mode(&copy) & !src_mode, 0, "{:o}", mode(&copy));
        }
    }

    /// A dropped script or image is never written out of the profile through
    /// a symbolic link.
    #[test]
    fn dropped_files_are_not_written_through_links() {
        use std::os::unix::fs::symlink;
        let profile = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let script = outside.path().join("outil.luau");
        std::fs::write(&script, "return {}\n").unwrap();
        let svg = outside.path().join("logo.svg");
        std::fs::write(&svg, "<svg/>").unwrap();
        let target = tempfile::tempdir().unwrap();

        // Links that lead nowhere yet, in the right directories.
        std::fs::create_dir_all(profile.path().join("scripts")).unwrap();
        std::fs::create_dir_all(profile.path().join("icons")).unwrap();
        symlink(
            target.path().join("outil.luau"),
            profile.path().join("scripts/outil.luau"),
        )
        .unwrap();
        symlink(
            target.path().join("logo.svg"),
            profile.path().join("icons/logo.svg"),
        )
        .unwrap();
        assert!(import_script(&script, profile.path()).is_err());
        assert!(import_icon(&svg, profile.path()).is_err());

        // Directories that are links.
        let linked = tempfile::tempdir().unwrap();
        symlink(target.path(), linked.path().join("scripts")).unwrap();
        symlink(target.path(), linked.path().join("icons")).unwrap();
        assert!(import_script(&script, linked.path()).is_err());
        assert!(import_icon(&svg, linked.path()).is_err());

        assert_eq!(std::fs::read_dir(target.path()).unwrap().count(), 0);

        // A link inside the profile, to another script or image of it.
        let profile = tempfile::tempdir().unwrap();
        for dir in ["scripts", "icons"] {
            std::fs::create_dir_all(profile.path().join(dir)).unwrap();
        }
        std::fs::write(profile.path().join("scripts/autre.luau"), "return {}\n").unwrap();
        std::fs::write(profile.path().join("icons/autre.svg"), "<svg/>").unwrap();
        symlink("autre.luau", profile.path().join("scripts/outil.luau")).unwrap();
        symlink("autre.svg", profile.path().join("icons/logo.svg")).unwrap();
        let e = import_script(&script, profile.path()).unwrap_err();
        assert!(e.contains("lien symbolique refusé"), "{e}");
        let e = import_icon(&svg, profile.path()).unwrap_err();
        assert!(e.contains("lien symbolique refusé"), "{e}");

        // A name the engine would refuse.
        let hidden = outside.path().join(".cache.luau");
        std::fs::write(&hidden, "return {}\n").unwrap();
        assert!(import_script(&hidden, profile.path()).is_err());
    }
}
