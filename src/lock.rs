//! One writer at a time per device: an advisory lock on a file of the
//! device's own folder — never in the shared folder, where locks mean nothing
//! across machines (§7). The standard library's file lock (`flock`, or
//! `LockFileEx` on Windows): an app's own lock on the same file excludes this
//! one too.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::Path;

/// Exclusive lock on `<dir>/<name>`, released on drop.
pub struct DirLock {
    file: File,
}

impl DirLock {
    pub fn exclusive(dir: &Path, name: &str) -> std::io::Result<Self> {
        let file = open(dir, name)?;
        file.lock()?;
        Ok(Self { file })
    }

    /// The lock if it is free now, `None` if another holder has it.
    pub fn try_exclusive(dir: &Path, name: &str) -> std::io::Result<Option<Self>> {
        let file = open(dir, name)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }
}

fn open(dir: &Path, name: &str) -> std::io::Result<File> {
    fs::create_dir_all(dir)?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(name))
}

impl Drop for DirLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}
