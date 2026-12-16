//! Writing files that hold secrets (passphrases, PSKs, chpasswd input).
//!
//! `fs::write` followed by `chmod 0600` leaves the secret world-readable
//! for the window between the two calls, and keeps an existing file's looser
//! mode until the chmod lands. [`write_private`] creates the file with mode
//! 0600 from the start and tightens an existing file *before* writing to it.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// Write `contents` to `path`, readable and writable by the owner only.
///
/// A new file is created 0600. An existing file is truncated, set to 0600,
/// and only then written, so the secret never sits in a file with a looser
/// mode.
pub fn write_private(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    let path = path.as_ref();
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(contents.as_ref())?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn scratch() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("dtx-secret-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn new_file_is_owner_only() {
        let dir = scratch();
        let p = dir.join("s");
        write_private(&p, "x:y\n").unwrap();
        assert_eq!(fs::metadata(&p).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&p).unwrap(), "x:y\n");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn existing_world_readable_file_is_tightened() {
        let dir = scratch();
        let p = dir.join("s");
        fs::write(&p, "old contents that are longer").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&p, "new").unwrap();
        assert_eq!(fs::metadata(&p).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&p).unwrap(), "new");
        let _ = fs::remove_dir_all(dir);
    }
}
