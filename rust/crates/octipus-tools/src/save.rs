//! Writing a file so that a full disk costs nothing: neither the old content
//! nor space for half of the new one. The file itself stays, with its owner,
//! mode and links. Where the file system cannot reserve space, a full disk can
//! still cut it.

use std::fs::{File, OpenOptions, remove_file};
use std::io::{ErrorKind, Result, Write as _};
use std::path::{Path, PathBuf};

/// Open `path` for [`fill`], its content untouched. True: it is new.
///
/// # Errors
/// As `File::create`.
pub fn open(path: &Path) -> Result<(File, bool)> {
    match OpenOptions::new().write(true).create_new(true).open(path) {
        // Also a link to nothing, which this creates.
        Err(e) if e.kind() == ErrorKind::AlreadyExists => OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map(|file| (file, false)),
        file => file.map(|file| (file, true)),
    }
}

/// Make `bytes` the whole content of the opened file. Without the space for
/// them an old file stays as it was and a new one goes again.
///
/// # Errors
/// The disk is full, or another write failure.
pub fn fill(mut file: File, new: bool, path: &Path, bytes: &[u8]) -> Result<()> {
    let regular = file.metadata()?.is_file();
    let mut write = || {
        if regular {
            reserve(&file, bytes.len())?;
        }
        file.write_all(bytes)?;
        if regular {
            file.set_len(bytes.len() as u64)?;
        }
        Ok(())
    };
    let written = write();
    if written.is_err() && new {
        let _ = remove_file(path);
    }
    written
}

/// Space for `len` bytes before the first is written. The size stays, so
/// what a failure leaves is the old content.
#[cfg(target_os = "linux")]
fn reserve(file: &File, len: usize) -> Result<()> {
    use rustix::fs::FallocateFlags;
    use rustix::io::Errno;
    if len == 0 {
        return Ok(());
    }
    match rustix::fs::fallocate(file, FallocateFlags::KEEP_SIZE, 0, len as u64) {
        Err(e @ (Errno::NOSPC | Errno::DQUOT)) => {
            // Some file systems keep what they could reserve; this gives it back.
            file.set_len(file.metadata()?.len())?;
            Err(e.into())
        }
        // Not every file system can; the write tells then.
        _ => Ok(()),
    }
}

// ponytail: without a reservation elsewhere; a full disk there cuts the file.
#[cfg(not(target_os = "linux"))]
#[allow(clippy::unnecessary_wraps)]
fn reserve(_: &File, _: usize) -> Result<()> {
    Ok(())
}

/// [`open`] and [`fill`].
///
/// # Errors
/// Theirs.
pub fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    let (file, new) = open(path)?;
    fill(file, new, path, bytes)
}

/// [`save`], off the async threads.
///
/// # Errors
/// Theirs.
pub async fn save_async(path: PathBuf, bytes: Vec<u8>) -> Result<()> {
    tokio::task::spawn_blocking(move || save(&path, &bytes))
        .await
        .map_err(std::io::Error::other)?
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn replaces_the_content_and_keeps_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let (path, other) = (dir.path().join("a"), dir.path().join("b"));
        for text in ["long enough", "short", "", "longer than before"] {
            save(&path, text.as_bytes()).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
        std::fs::hard_link(&path, &other).unwrap();
        save(&path, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "new");
        assert!(save(dir.path(), b"new").is_err());
    }

    /// A size no disk has room for stands for the full disk.
    #[cfg(target_os = "linux")]
    #[test]
    fn no_space_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, "precious").unwrap();
        let (file, _) = open(&path).unwrap();
        assert!(reserve(&file, 1 << 42).is_err_and(|e| e.kind() == ErrorKind::StorageFull));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "precious");
    }
}
