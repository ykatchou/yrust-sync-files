//! One writer at a time per device: an advisory lock on a file of the
//! device's own folder — never in the shared folder, where locks mean nothing
//! across machines (§7). `flock` on Unix, called directly — the standard
//! library's `File::lock` is not implemented on Android (it returns
//! "unsupported": every sync of the phone failed) —, `LockFileEx` on Windows
//! through the standard library. An app's own lock on the same file excludes
//! this one too.

use std::fs::{self, File, OpenOptions};
use std::path::Path;

/// Exclusive lock on `<dir>/<name>`, released on drop.
pub struct DirLock {
    file: File,
}

impl DirLock {
    pub fn exclusive(dir: &Path, name: &str) -> std::io::Result<Self> {
        let file = open(dir, name)?;
        imp::lock(&file)?;
        Ok(Self { file })
    }

    /// The lock if it is free now, `None` if another holder has it.
    pub fn try_exclusive(dir: &Path, name: &str) -> std::io::Result<Option<Self>> {
        let file = open(dir, name)?;
        Ok(imp::try_lock(&file)?.then_some(Self { file }))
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
        imp::unlock(&self.file);
    }
}

#[cfg(unix)]
mod imp {
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;

    fn flock(file: &File, op: libc::c_int) -> io::Result<()> {
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
                return Ok(());
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    pub fn lock(file: &File) -> io::Result<()> {
        flock(file, libc::LOCK_EX)
    }

    /// True when taken, false when another holder has it.
    pub fn try_lock(file: &File) -> io::Result<bool> {
        match flock(file, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn unlock(file: &File) {
        let _ = flock(file, libc::LOCK_UN);
    }
}

#[cfg(not(unix))]
mod imp {
    use std::fs::{File, TryLockError};
    use std::io;

    pub fn lock(file: &File) -> io::Result<()> {
        file.lock()
    }

    pub fn try_lock(file: &File) -> io::Result<bool> {
        match file.try_lock() {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    pub fn unlock(file: &File) {
        let _ = file.unlock();
    }
}
