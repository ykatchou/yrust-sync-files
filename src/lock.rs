//! One writer at a time per device: an advisory lock on a file of the
//! device's own folder — never in the shared folder, where locks mean nothing
//! across machines (§7). `fs2` (flock): an app's own lock on the same file
//! excludes this one too.

use fs2::FileExt;
use std::fs::{self, File, OpenOptions};
use std::path::Path;

/// Exclusive lock on `<dir>/<name>`, released on drop.
pub struct DirLock {
    file: File,
}

impl DirLock {
    pub fn exclusive(dir: &Path, name: &str) -> std::io::Result<Self> {
        let file = open(dir, name)?;
        file.lock_exclusive()?;
        Ok(Self { file })
    }

    /// The lock if it is free now, `None` if another holder has it.
    pub fn try_exclusive(dir: &Path, name: &str) -> std::io::Result<Option<Self>> {
        let file = open(dir, name)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self { file })),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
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
        let _ = FileExt::unlock(&self.file);
    }
}
