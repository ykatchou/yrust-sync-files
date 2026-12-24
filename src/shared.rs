//! The shared side of a sync (§6, §10): a folder of the file system
//! ([`FsShared`]), or any store with the same few operations — on Android, a
//! document tree of a provider (Google Drive, Dropbox…) picked in the
//! system's picker, which has no path.

use crate::error::{Error, Result};
use crate::files;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// By relative path (`journal/<device>/<file>.jsonl`).
pub trait Shared: Send + Sync {
    /// What it is, for the status and the messages (a path, a URI).
    fn describe(&self) -> String;
    /// It can be used now (it exists, it is still granted): a sync never creates it.
    fn reachable(&self) -> Result<()>;
    /// Its journal files (`journal/**/*.jsonl`, and the compressed heads,
    /// `*.jsonl.xz`, §21; hidden and empty ones aside): relative path → length.
    fn files(&self) -> Result<BTreeMap<PathBuf, u64>>;
    fn read(&self, rel: &Path) -> Result<Vec<u8>>;
    /// Write a whole file (its folders made inside the root), replacing it.
    fn write(&self, rel: &Path, bytes: &[u8]) -> Result<()>;
    fn exists(&self, rel: &Path) -> bool;
    /// Changed in the last 30 s: maybe still being written by the sync app.
    fn fresh(&self, rel: &Path) -> bool;
    /// Whether [`Shared::files`] may give an old length for a file that grew
    /// (a cloud provider listing from its cache; default: no). A sync then
    /// reads the head each other device is filling, whatever its length (§21).
    fn stale_lengths(&self) -> bool {
        false
    }
    /// Whether [`Shared::remove`] works (default: no). A store that cannot
    /// remove keeps its covered files (harmless: one more file to list), and
    /// a sync does not even read them.
    fn can_remove(&self) -> bool {
        false
    }
    /// Remove a file a complete pack on this side covers (§18), the only
    /// removal a sync ever makes — asked only when [`Shared::can_remove`].
    fn remove(&self, rel: &Path) -> Result<()> {
        Err(Error::Other(format!(
            "{}: cannot remove here",
            rel.display()
        )))
    }
}

/// A shared folder of the file system.
#[derive(Debug, Clone)]
pub struct FsShared(pub PathBuf);

impl Shared for FsShared {
    fn describe(&self) -> String {
        self.0.display().to_string()
    }
    fn reachable(&self) -> Result<()> {
        if self.0.is_dir() {
            Ok(())
        } else {
            Err(Error::Missing(self.0.display().to_string()))
        }
    }
    fn files(&self) -> Result<BTreeMap<PathBuf, u64>> {
        Ok(files::shared_files(&self.0))
    }
    fn read(&self, rel: &Path) -> Result<Vec<u8>> {
        files::read(&self.0.join(rel))
    }
    fn write(&self, rel: &Path, bytes: &[u8]) -> Result<()> {
        files::write(&self.0, &self.0.join(rel), bytes)
    }
    fn exists(&self, rel: &Path) -> bool {
        self.0.join(rel).exists()
    }
    fn fresh(&self, rel: &Path) -> bool {
        files::fresh(&self.0.join(rel))
    }
    fn can_remove(&self) -> bool {
        true
    }
    fn remove(&self, rel: &Path) -> Result<()> {
        std::fs::remove_file(self.0.join(rel))
            .map_err(|e| Error::Other(format!("{}: {e}", rel.display())))
    }
}
