//! The private directory of the running session: `$XDG_RUNTIME_DIR/deckoder`.
//!
//! The daemon's socket, its instance lock and the KWin scripts live there. It must
//! belong to the user and be closed to everyone else: without `XDG_RUNTIME_DIR`
//! there is no fallback to a shared directory such as `/tmp`.

use std::io::{Error, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// `$XDG_RUNTIME_DIR/deckoder`, without checking or creating anything; `None`
/// if `XDG_RUNTIME_DIR` is not set to an absolute path.
pub fn runtime_dir_path() -> Option<PathBuf> {
    let base = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    base.is_absolute().then(|| base.join("deckoder"))
}

/// `$XDG_RUNTIME_DIR/deckoder`, created if needed. Fails if `XDG_RUNTIME_DIR`
/// is not set, or if either directory is not the user's own and private.
pub fn runtime_dir() -> std::io::Result<PathBuf> {
    let dir = runtime_dir_path().ok_or_else(|| {
        Error::new(
            ErrorKind::NotFound,
            "XDG_RUNTIME_DIR n'est pas défini : aucun répertoire privé pour le socket et les scripts KWin",
        )
    })?;
    check_private_dir(dir.parent().expect("joined above"))?;
    make_private_dir(&dir)?;
    Ok(dir)
}

/// Creates `dir` with mode 0700 if it does not exist, then checks it as
/// [`check_private_dir`] does. A directory of the user's own that others may
/// enter is closed to them.
pub fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(with_path(dir, e)),
    }
    let meta = std::fs::symlink_metadata(dir).map_err(|e| with_path(dir, e))?;
    if meta.is_dir() && meta.uid() == current_uid()? && meta.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| with_path(dir, e))?;
    }
    check_private_dir(dir)
}

/// Fails unless `dir` is a directory (not a link to one) owned by the user, that
/// no one else can read, enter or write.
pub fn check_private_dir(dir: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(dir).map_err(|e| with_path(dir, e))?;
    let problem = if !meta.is_dir() {
        Some("n'est pas un répertoire")
    } else if meta.uid() != current_uid()? {
        Some("appartient à un autre utilisateur")
    } else if meta.mode() & 0o077 != 0 {
        Some("est accessible à d'autres utilisateurs")
    } else {
        None
    };
    match problem {
        Some(p) => Err(Error::new(
            ErrorKind::PermissionDenied,
            format!("{} {p}", dir.display()),
        )),
        None => Ok(()),
    }
}

/// The user the process runs as: the owner of `/proc/self`.
fn current_uid() -> std::io::Result<u32> {
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .map_err(|e| with_path(Path::new("/proc/self"), e))
}

fn with_path(path: &Path, e: Error) -> Error {
    Error::new(e.kind(), format!("{} : {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_dirs_are_created_closed_and_checked() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("deckoder");
        make_private_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        // A directory others can enter is closed when it is the user's own.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        make_private_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        // A link, even to a private directory, or a shared one is refused.
        let link = tmp.path().join("lien");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(check_private_dir(&link).is_err());
        assert!(check_private_dir(Path::new("/tmp")).is_err());
        assert!(check_private_dir(Path::new("/")).is_err());
    }
}
