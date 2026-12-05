//! The sync of a device's journal with the shared side (§6, §7, §9):
//!
//! - the data folder stays the device's main copy; only its `journal/` tree
//!   is ever copied;
//! - a sync copies both ways every journal file the other side lacks — of
//!   every device, so each side is a whole replica and repairs the other;
//! - nothing is ever deleted, and a file is never replaced by content that
//!   does not start with its own: a longer copy that extends a shorter one
//!   wins (a partial download), unless the shorter one in the shared folder
//!   changed in the last 30 s (the sync app may still be writing it); two
//!   copies that differ otherwise are both kept, on both sides
//!   (`<stem>~<hash>.jsonl`), the app reading events once by id;
//! - a sync error never fails a change: it is recorded (the status file) and
//!   the next sync catches up. The shared folder is never created by a sync.

use crate::error::Error;
use crate::files::{self, JOURNAL_DIR, beside, read, write};
use crate::lock::DirLock;
use crate::shared::{FsShared, Shared};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// How often a long-running process (GUI, server) syncs a folder (§7).
pub const POLL_EVERY: Duration = Duration::from_secs(5);

/// Where the sync stands (this device), for the app's status display.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Status {
    /// The folder this status is about.
    pub folder: String,
    pub last_sync: Option<DateTime<Utc>>,
    /// The last sync failed: why (the last good one is kept in `last_sync`).
    pub error: Option<String>,
    /// Files copied by the last sync that copied something.
    pub pulled: usize,
    pub pushed: usize,
    /// Files whose two copies differ (both kept), as of the last sync.
    pub diverged: Vec<String>,
}

/// What one sync did (relative paths, `journal/<device>/<file>`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub pulled: Vec<PathBuf>,
    pub pushed: Vec<PathBuf>,
    pub diverged: Vec<PathBuf>,
    /// Shorter copies left for later (being written).
    pub waiting: usize,
}

impl Report {
    pub fn changed(&self) -> bool {
        !self.pulled.is_empty() || !self.pushed.is_empty()
    }

    /// Add another sync's report (a folder and a cloud account).
    pub fn merge(&mut self, other: Report) {
        self.pulled.extend(other.pulled);
        self.pushed.extend(other.pushed);
        self.diverged.extend(other.diverged);
        self.waiting += other.waiting;
    }
}

/// How the two sides compare, without changing anything (§12).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Compare {
    pub only_here: usize,
    pub only_there: usize,
    pub differ: usize,
}

/// This device's own journal folder (`journal/<device>`), and the lock its
/// journal writer takes: a file brought into it is written under that lock,
/// so the writer numbers `seq` after it (§5, a reinstall).
#[derive(Clone, Debug)]
pub struct Own {
    device: Device,
    lock_dir: PathBuf,
    lock_name: String,
}

#[derive(Clone, Debug)]
enum Device {
    Id(String),
    /// Read when needed (a device id chosen at the first write).
    File(PathBuf),
}

impl Own {
    pub fn new(
        device: impl Into<String>,
        lock_dir: impl Into<PathBuf>,
        lock_name: impl Into<String>,
    ) -> Self {
        Self {
            device: Device::Id(device.into()),
            lock_dir: lock_dir.into(),
            lock_name: lock_name.into(),
        }
    }

    /// The device id is the content of `file` (trimmed), read when needed.
    pub fn from_file(
        file: impl Into<PathBuf>,
        lock_dir: impl Into<PathBuf>,
        lock_name: impl Into<String>,
    ) -> Self {
        Self {
            device: Device::File(file.into()),
            lock_dir: lock_dir.into(),
            lock_name: lock_name.into(),
        }
    }

    pub fn device(&self) -> Option<String> {
        let id = match &self.device {
            Device::Id(id) => id.clone(),
            Device::File(f) => std::fs::read_to_string(f).unwrap_or_default(),
        };
        let id = id.trim().to_string();
        (!id.is_empty()).then_some(id)
    }

    /// `journal/<device>`.
    pub fn folder(&self) -> Option<PathBuf> {
        self.device().map(|d| Path::new(JOURNAL_DIR).join(d))
    }

    /// The journal lock when `rel` is in this device's own folder.
    pub fn guard(&self, rel: &Path) -> crate::Result<Option<DirLock>> {
        match self.folder() {
            Some(own) if rel.starts_with(&own) => {
                DirLock::exclusive(&self.lock_dir, &self.lock_name)
                    .map(Some)
                    .map_err(|e| Error::Other(e.to_string()))
            }
            _ => Ok(None),
        }
    }
}

type Messages = Arc<dyn Fn(&Error) -> String + Send + Sync>;

/// The sync of one data folder with one shared side.
#[derive(Clone)]
pub struct Mirror {
    /// The shared side, as shown (its path, or a store's description).
    pub folder: PathBuf,
    /// The data folder: the root of this device's `journal/`.
    data: PathBuf,
    /// Where the status file and the sync lock go (the device's local folder).
    state: PathBuf,
    shared: Arc<dyn Shared>,
    own: Option<Own>,
    sync_lock: String,
    status_file: String,
    messages: Option<Messages>,
}

impl std::fmt::Debug for Mirror {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mirror")
            .field("folder", &self.folder)
            .field("data", &self.data)
            .field("state", &self.state)
            .finish()
    }
}

impl Mirror {
    /// `data`'s journal with the folder `folder`. The status (`sync.json`)
    /// and the lock (`sync.lock`) go in `data` until `state_dir` says otherwise.
    pub fn new(folder: impl Into<PathBuf>, data: impl Into<PathBuf>) -> Self {
        let folder = folder.into();
        Self::with_shared(Arc::new(FsShared(folder.clone())), data).named(folder)
    }

    /// Through another store than a folder of the file system.
    pub fn with_shared(shared: Arc<dyn Shared>, data: impl Into<PathBuf>) -> Self {
        let data = data.into();
        Self {
            folder: PathBuf::from(shared.describe()),
            state: data.clone(),
            data,
            shared,
            own: None,
            sync_lock: "sync.lock".into(),
            status_file: "sync.json".into(),
            messages: None,
        }
    }

    fn named(mut self, folder: PathBuf) -> Self {
        self.folder = folder;
        self
    }

    /// Where the status file and the sync lock go.
    pub fn state_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.state = dir.into();
        self
    }

    /// This device's own folder and its journal lock (see [`Own`]).
    pub fn own(mut self, own: Own) -> Self {
        self.own = Some(own);
        self
    }

    pub fn sync_lock(mut self, name: impl Into<String>) -> Self {
        self.sync_lock = name.into();
        self
    }

    pub fn status_file(mut self, name: impl Into<String>) -> Self {
        self.status_file = name.into();
        self
    }

    /// How an error reads in the status and the results (the app's language).
    pub fn messages(mut self, f: impl Fn(&Error) -> String + Send + Sync + 'static) -> Self {
        self.messages = Some(Arc::new(f));
        self
    }

    pub fn data(&self) -> &Path {
        &self.data
    }

    fn text(&self, e: &Error) -> String {
        match &self.messages {
            Some(f) => f(e),
            None => e.to_string(),
        }
    }

    pub fn status(&self) -> Status {
        std::fs::read_to_string(self.state.join(&self.status_file))
            .ok()
            .and_then(|s| serde_json::from_str::<Status>(&s).ok())
            .filter(|s| s.folder == self.folder.display().to_string())
            .unwrap_or_default()
    }

    fn write_status(&self, change: impl FnOnce(&mut Status)) {
        let mut s = self.status();
        s.folder = self.folder.display().to_string();
        change(&mut s);
        if let Ok(json) = serde_json::to_string_pretty(&s) {
            let _ = files::write_atomic(
                &self.state.join(&self.status_file),
                format!("{json}\n").as_bytes(),
            );
        }
    }

    /// Note a failed sync, keeping the last good one.
    pub fn record_error(&self, e: &str) {
        self.write_status(|s| s.error = Some(e.to_string()));
    }

    /// The shared side can be used now: a sync app that is not running must
    /// not get a plain local folder created in its place.
    pub fn reachable(&self) -> Result<(), String> {
        self.shared.reachable().map_err(|e| self.text(&e))
    }

    /// Copy what each side lacks to the other, waiting for another sync of
    /// this device to finish. The status is updated.
    pub fn sync(&self) -> Result<Report, String> {
        let _lock = self.lock()?;
        self.sync_locked(true)
    }

    /// Like `sync`, unless another process of this device is syncing (`None`).
    pub fn try_sync(&self) -> Option<Result<Report, String>> {
        match DirLock::try_exclusive(&self.state, &self.sync_lock) {
            Ok(Some(_lock)) => Some(self.sync_locked(true)),
            Ok(None) => None,
            Err(e) => Some(Err(e.to_string())),
        }
    }

    /// Only bring the shared side's new files here (before a write: this
    /// device's own files from an earlier install keep `seq` right).
    pub fn pull(&self) -> Result<Report, String> {
        let _lock = self.lock()?;
        self.sync_locked(false)
    }

    /// Only this device's own files from the shared side, without waiting
    /// for another sync (then skipped: `None`) nor recording a status. Cheap
    /// enough before a write in a GUI thread: keeps `seq` right after a
    /// reinstall even before the first full sync. `None` too without [`Own`].
    pub fn pull_own(&self) -> Option<Result<Report, String>> {
        let only = self.own.as_ref()?.folder()?;
        let _lock = DirLock::try_exclusive(&self.state, &self.sync_lock).ok()??;
        Some(
            self.shared
                .reachable()
                .and_then(|()| self.copy_both_ways(false, Some(&only)))
                .map_err(|e| self.text(&e)),
        )
    }

    fn lock(&self) -> Result<DirLock, String> {
        DirLock::exclusive(&self.state, &self.sync_lock).map_err(|e| e.to_string())
    }

    fn sync_locked(&self, push: bool) -> Result<Report, String> {
        let result = self
            .shared
            .reachable()
            .and_then(|()| self.copy_both_ways(push, None))
            .map_err(|e| self.text(&e));
        match &result {
            Ok(r) => self.write_status(|s| {
                s.last_sync = Some(Utc::now());
                s.error = None;
                if r.changed() {
                    s.pulled = r.pulled.len();
                    s.pushed = r.pushed.len();
                }
                s.diverged = r.diverged.iter().map(|p| p.display().to_string()).collect();
            }),
            Err(e) => self.write_status(|s| s.error = Some(e.clone())),
        }
        result
    }

    fn guard(&self, rel: &Path) -> crate::Result<Option<DirLock>> {
        match &self.own {
            Some(own) => own.guard(rel),
            None => Ok(None),
        }
    }

    /// The algorithm of §6.
    fn copy_both_ways(&self, push: bool, only: Option<&Path>) -> crate::Result<Report> {
        let lr = self.data.as_path();
        let sh = self.shared.as_ref();
        files::own_root(lr)?;
        let here = files::files(&self.data, only);
        let there: std::collections::BTreeMap<PathBuf, u64> = sh
            .files()?
            .into_iter()
            .filter(|(k, _)| only.is_none_or(|o| k.starts_with(o)))
            .collect();
        let mut report = Report::default();
        let mut rels: Vec<&PathBuf> = here.keys().chain(there.keys()).collect();
        rels.sort();
        rels.dedup();
        for rel in rels {
            let a = self.data.join(rel);
            match (here.get(rel), there.get(rel)) {
                (Some(_), None) if push => {
                    sh.write(rel, &read(&a)?)?;
                    report.pushed.push(rel.clone());
                }
                (None, Some(_)) => {
                    let _own = self.guard(rel)?;
                    write(lr, &a, &sh.read(rel)?)?;
                    report.pulled.push(rel.clone());
                }
                (Some(x), Some(y)) if x != y => {
                    let (mine, theirs) = (read(&a)?, sh.read(rel)?);
                    if mine.starts_with(&theirs) {
                        if push {
                            if sh.fresh(rel) {
                                report.waiting += 1;
                            } else {
                                sh.write(rel, &mine)?;
                                report.pushed.push(rel.clone());
                            }
                        }
                    } else if theirs.starts_with(&mine) {
                        let _own = self.guard(rel)?;
                        write(lr, &a, &theirs)?;
                        report.pulled.push(rel.clone());
                    } else {
                        // Two different contents under one name: keep both, on both sides.
                        let theirs_here = self.data.join(beside(rel, &theirs));
                        if !theirs_here.exists() {
                            let _own = self.guard(rel)?;
                            write(lr, &theirs_here, &theirs)?;
                        }
                        let mine_there = beside(rel, &mine);
                        if push && !sh.exists(&mine_there) {
                            sh.write(&mine_there, &mine)?;
                        }
                        report.diverged.push(rel.clone());
                    }
                }
                _ => {}
            }
        }
        Ok(report)
    }

    /// Files on one side only, or different, without copying anything.
    pub fn compare(&self) -> Result<Compare, String> {
        self.reachable()?;
        let here = files::files(&self.data, None);
        let there = self.shared.files().map_err(|e| self.text(&e))?;
        Ok(Compare {
            only_here: here.keys().filter(|k| !there.contains_key(*k)).count(),
            only_there: there.keys().filter(|k| !here.contains_key(*k)).count(),
            differ: here
                .iter()
                .filter(|(k, n)| there.get(*k).is_some_and(|m| m != *n))
                .count(),
        })
    }
}
