//! The sync of a device's journal with the shared side (§6, §7, §9):
//!
//! - the data folder stays the device's main copy; only its `journal/` tree
//!   is ever copied;
//! - a sync copies both ways every journal file the other side lacks — of
//!   every device, so each side is a whole replica and repairs the other;
//! - nothing is ever lost, and a file is never replaced by content that
//!   does not start with its own: a longer copy that extends a shorter one
//!   wins (a partial download), unless the shorter one in the shared folder
//!   changed in the last 30 s (the sync app may still be writing it); two
//!   copies that differ otherwise are both kept, on both sides
//!   (`<stem>~<hash>.jsonl`), the app reading events once by id;
//! - the only removal: a file a verified pack holds byte for byte, once that
//!   pack is verified on both sides, and after the file is kept in the
//!   device's attic (§18, §20) — every removal and copy is traced there;
//! - a sync error never fails a change: it is recorded (the status file) and
//!   the next sync catches up; a file that fails does not keep the others
//!   from travelling. The shared folder is never created by a sync.

use crate::error::{Error, Fails};
use crate::files::{self, JOURNAL_DIR, beside, read, write};
use crate::head::{self, Lines, Seen};
use crate::lock::DirLock;
use crate::pack::{self, Check, Coverage};
use crate::safe::{Safe, Trace};
use crate::shared::{FsShared, Shared};
use chrono::{DateTime, Datelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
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
    /// Packs whose copy does not hold what it lists, as of the last sync
    /// (nothing is removed on their word).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unverified: Vec<String>,
    /// Heads (§21) that must exist on the shared side but that its listing
    /// does not show yet: another device's new events may be missing until
    /// the provider refreshes (opening the folder in its app does it).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hidden: Vec<String>,
}

/// What one sync did (relative paths, `journal/<device>/<file>`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub pulled: Vec<PathBuf>,
    pub pushed: Vec<PathBuf>,
    pub diverged: Vec<PathBuf>,
    /// Shorter copies left for later (being written).
    pub waiting: usize,
    /// Files removed here, and on the shared side, because a pack verified
    /// on both sides holds them (§18); each one kept in the attic first.
    pub removed: Vec<PathBuf>,
    pub removed_there: Vec<PathBuf>,
    /// Packs whose whole copy does not hold what it lists.
    pub unverified: Vec<PathBuf>,
    /// Heads the listing should show and does not (see [`Status::hidden`]).
    pub hidden: Vec<PathBuf>,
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
        self.removed.extend(other.removed);
        self.removed_there.extend(other.removed_there);
        self.unverified.extend(other.unverified);
        self.hidden.extend(other.hidden);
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

/// The heads last seen the same on both sides (in the state folder).
const SEEN: &str = "sync-heads.json";
/// How long a device without any head is thought to be only not listed yet (§21).
const RECENT_DAYS: u64 = 60;

/// The journal files of each side of a sync: relative path → length.
struct Sides {
    here: BTreeMap<PathBuf, u64>,
    /// Heads aside.
    there: BTreeMap<PathBuf, u64>,
    /// The heads there, by their name here: length, compressed.
    heads: BTreeMap<PathBuf, u64>,
    seen: Seen,
}

impl Sides {
    fn new(here: BTreeMap<PathBuf, u64>, all: BTreeMap<PathBuf, u64>, seen: Seen) -> Self {
        let mut there = BTreeMap::new();
        let mut heads = BTreeMap::new();
        for (rel, n) in all {
            match head::of_shared(&rel) {
                Some(h) => drop(heads.insert(h, n)),
                // A conflict copy of a compressed head: no journal file.
                None if rel.extension().is_none_or(|x| x != "jsonl") => {}
                None => drop(there.insert(rel, n)),
            }
        }
        Self {
            here,
            there,
            heads,
            seen,
        }
    }

    /// The head `rel` was last seen the same on both sides, and neither
    /// copy changed since.
    fn in_step(&self, rel: &Path) -> bool {
        let here = self.here.get(rel).copied().unwrap_or(0);
        self.heads
            .get(rel)
            .is_some_and(|n| self.seen.get(rel) == Some((*n, here)))
    }
}

/// The lines of the heads of each device folder, read once per sync and per
/// side, when needed.
#[derive(Default)]
struct Held {
    here: BTreeMap<PathBuf, Option<Lines>>,
    there: BTreeMap<PathBuf, Option<Lines>>,
}

impl Held {
    fn here(&mut self, m: &Mirror, folder: &Path, heads: &[(PathBuf, u64)]) -> Option<&Lines> {
        self.here
            .entry(folder.to_path_buf())
            .or_insert_with(|| head::lines_of(&m.data, heads).ok())
            .as_ref()
    }

    fn there(&mut self, m: &Mirror, folder: &Path, heads: &[(PathBuf, u64)]) -> Option<&Lines> {
        self.there
            .entry(folder.to_path_buf())
            .or_insert_with(|| {
                let mut lines = Lines::new();
                for (rel, _) in heads {
                    let bytes = m.shared.read(&head::shared_rel(rel)).ok()?;
                    let (bytes, true) = head::expand(&bytes) else {
                        return None;
                    };
                    lines.extend(head::whole_lines(&bytes).map(<[u8]>::to_vec));
                }
                Some(lines)
            })
            .as_ref()
    }
}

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
    safe: Option<Safe>,
    via: String,
    heads: bool,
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
            safe: None,
            via: "folder".into(),
            heads: false,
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

    /// Where the attic and the trace go (default: the state folder).
    pub fn safe(mut self, safe: Safe) -> Self {
        self.safe = Some(safe);
        self
    }

    /// How this sync is named in the trace (default `folder`).
    pub fn via(mut self, via: impl Into<String>) -> Self {
        self.via = via.into();
        self
    }

    /// Share this device's events through its heads (§21): one file per
    /// month that only grows, compressed, instead of one per write. The small files stay here; those
    /// the heads hold leave the shared side (once, into the attic). Heads of
    /// other devices are read whatever this says. Not for a journal also
    /// shared through a cloud API ([`crate::sync_remote`] leaves heads out).
    pub fn heads(mut self, on: bool) -> Self {
        self.heads = on;
        self
    }

    /// The attic and the trace of this device.
    pub fn the_safe(&self) -> Safe {
        self.safe.clone().unwrap_or_else(|| Safe::new(&self.state))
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
        let _lock = self.lock().inspect_err(|e| self.record_error(e))?;
        self.sync_locked(true)
    }

    /// Like `sync`, unless another process of this device is syncing (`None`).
    pub fn try_sync(&self) -> Option<Result<Report, String>> {
        match DirLock::try_exclusive(&self.state, &self.sync_lock) {
            Ok(Some(_lock)) => Some(self.sync_locked(true)),
            Ok(None) => None,
            Err(e) => {
                // A lock that cannot be taken stops every sync: said, not silent.
                self.record_error(&e.to_string());
                Some(Err(e.to_string()))
            }
        }
    }

    /// Only bring the shared side's new files here (before a write: this
    /// device's own files from an earlier install keep `seq` right).
    pub fn pull(&self) -> Result<Report, String> {
        let _lock = self.lock().inspect_err(|e| self.record_error(e))?;
        self.sync_locked(false)
    }

    /// Only this device's own files from the shared side, without waiting
    /// for another sync (then skipped: `None`) nor recording a status. Cheap
    /// enough before a write in a GUI thread: keeps `seq` right after a
    /// reinstall even before the first full sync. `None` too without [`Own`].
    pub fn pull_own(&self) -> Option<Result<Report, String>> {
        let only = self.own.as_ref()?.folder()?;
        let _lock = DirLock::try_exclusive(&self.state, &self.sync_lock).ok()??;
        let mut report = Report::default();
        let result = self
            .shared
            .reachable()
            .and_then(|()| self.copy_both_ways(false, Some(&only), &mut report))
            .map_err(|e| self.text(&e));
        // What was copied is traced even when a later file failed.
        self.the_safe().trace_report(&self.via, &report);
        Some(result.map(|()| report))
    }

    fn lock(&self) -> Result<DirLock, String> {
        DirLock::exclusive(&self.state, &self.sync_lock).map_err(|e| e.to_string())
    }

    fn sync_locked(&self, push: bool) -> Result<Report, String> {
        let mut report = Report::default();
        let result = self
            .shared
            .reachable()
            .and_then(|()| self.copy_both_ways(push, None, &mut report))
            .map_err(|e| self.text(&e));
        let safe = self.the_safe();
        // What was copied is traced even when a later file failed.
        safe.trace_report(&self.via, &report);
        let before = self.status();
        match &result {
            Ok(()) => {
                let r = &report;
                let unverified: Vec<String> =
                    r.unverified.iter().map(|p| files::rel_text(p)).collect();
                safe.trace(
                    &unverified
                        .iter()
                        .filter(|p| !before.unverified.contains(p))
                        .map(|p| Trace::new(&self.via, "unverified", p))
                        .collect::<Vec<_>>(),
                );
                self.write_status(|s| {
                    s.last_sync = Some(Utc::now());
                    s.error = None;
                    if r.changed() {
                        s.pulled = r.pulled.len();
                        s.pushed = r.pushed.len();
                    }
                    s.diverged = r.diverged.iter().map(|p| p.display().to_string()).collect();
                    s.unverified = unverified;
                    s.hidden = r.hidden.iter().map(|p| files::rel_text(p)).collect();
                })
            }
            Err(e) => {
                if before.error.as_ref() != Some(e) {
                    safe.trace(&[Trace::new(&self.via, "error", "").note(e.clone())]);
                }
                self.write_status(|s| s.error = Some(e.clone()))
            }
        }
        result.map(|()| report)
    }

    fn guard(&self, rel: &Path) -> crate::Result<Option<DirLock>> {
        match &self.own {
            Some(own) => own.guard(rel),
            None => Ok(None),
        }
    }

    /// The algorithm of §6.
    /// What it did, even when it fails midway, is in `report`.
    fn copy_both_ways(
        &self,
        push: bool,
        only: Option<&Path>,
        report: &mut Report,
    ) -> crate::Result<()> {
        let sh = self.shared.as_ref();
        files::own_root(&self.data)?;
        let mut sides = Sides::new(
            files::files(&self.data, only),
            sh.files()?
                .into_iter()
                .filter(|(k, _)| only.is_none_or(|o| k.starts_with(o)))
                .collect(),
            self.seen(),
        );
        // A file that fails is skipped, the others still travel (§6).
        let mut fails = Fails::default();
        let rels: BTreeSet<PathBuf> = sides
            .here
            .keys()
            .chain(sides.there.keys())
            .cloned()
            .collect();
        // The verified packs of both sides, and the files they cover (§18):
        // those are not copied (the pack carries them).
        let mut cover = Coverage::default();
        for rel in rels.iter().filter(|r| pack::is_pack(r)) {
            let checked = match (sides.here.get(rel), sides.there.get(rel)) {
                // Ours, checked once (a pack is written whole).
                (Some(x), y) if y.is_none_or(|y| x >= y) => {
                    pack::check_file(&self.data.join(rel)).map(|c| (c, *x))
                }
                _ => sh.read(rel).map(|b| (pack::check(&b), b.len() as u64)),
            };
            match fails.file(rel, checked)? {
                Some((Check::Verified(m), len)) => cover.add_verified(rel, len, &m),
                Some((Check::Damaged, _)) => report.unverified.push(rel.clone()),
                Some((Check::Partial, _)) | None => {}
            }
        }
        let before = sides.seen.clone();
        let done = self.sync_heads(push, only, &mut sides, &mut fails, report);
        if sides.seen != before
            && let Ok(json) = serde_json::to_vec(&sides.seen)
        {
            // Only a memory: without it, the heads are compared again.
            let _ = files::write_atomic(&self.state.join(SEEN), &json);
        }
        done?;
        let heads = self.heads && push && only.is_none();
        let mut held = Held::default();
        for rel in rels.iter().filter(|r| !head::is_head(r)) {
            let lens = (sides.here.get(rel).copied(), sides.there.get(rel).copied());
            let listed = |n: Option<u64>| n.is_some_and(|n| cover.listed(rel, n));
            if listed(lens.0) || listed(lens.1) || fails.failed(rel) {
                continue;
            }
            // Nothing to do: as long on both sides (files are immutable), or
            // ours only and nothing is pushed.
            if lens.0 == lens.1 || (lens.1.is_none() && !push) {
                continue;
            }
            // The heads carry it (§21).
            if heads && lens.1.is_none() && self.held(rel, &sides, &mut held) {
                continue;
            }
            let done = self.copy_one(rel, lens, push, &mut sides, report);
            fails.file(rel, done)?;
        }
        if !cover.is_empty() {
            self.remove_covered(&cover, &sides, push, &mut fails, report)?;
        }
        if heads {
            // What a pack just filed away is not there to look at any more.
            sides.here.retain(|r, _| !report.removed.contains(r));
            sides.there.retain(|r, _| !report.removed_there.contains(r));
            self.remove_held(&cover, &mut sides, &mut held, &mut fails, report)?;
        }
        fails.end()
    }

    // ---------- Heads (§21) ----------

    fn is_own(&self, rel: &Path) -> bool {
        let own = self.own.as_ref().and_then(Own::folder);
        own.is_some_and(|f| rel.starts_with(f))
    }

    fn seen(&self) -> Seen {
        let folder = self.folder.display().to_string();
        std::fs::read(self.state.join(SEEN))
            .ok()
            .and_then(|b| serde_json::from_slice::<Seen>(&b).ok())
            .filter(|s| s.folder == folder)
            .unwrap_or(Seen {
                folder,
                ..Default::default()
            })
    }

    /// The heads of both sides, first: other devices' brought here, this
    /// device's completed with what it wrote, then sent.
    fn sync_heads(
        &self,
        push: bool,
        only: Option<&Path>,
        sides: &mut Sides,
        fails: &mut Fails,
        report: &mut Report,
    ) -> crate::Result<()> {
        let all: BTreeSet<PathBuf> = sides
            .here
            .keys()
            .filter(|r| head::is_head(r))
            .chain(sides.heads.keys())
            .cloned()
            .collect();
        let mut own_failed = false;
        for rel in &all {
            let own = self.is_own(rel);
            let done = self.take_head(rel, own, push, sides, report);
            if fails.file(rel, done)?.is_none() && own {
                own_failed = true;
            }
        }
        if self.shared.stale_lengths() && only.is_none() {
            self.look_for_hidden(sides, report);
        }
        let Some(own) = self.own.as_ref().filter(|_| push && only.is_none()) else {
            return Ok(());
        };
        let (Some(device), Some(folder)) = (own.device(), own.folder()) else {
            return Ok(());
        };
        // Not built on a copy of ours that could not be read.
        if own_failed || !crate::journal::valid_device(&device) {
            return Ok(());
        }
        if self.heads {
            let _own = own.guard(&folder)?;
            for (rel, len) in head::build(&self.data, &device)? {
                sides.here.insert(rel, len);
            }
        }
        let mine = head::in_folder(&sides.here, &folder);
        for (rel, _) in &mine {
            if sides.in_step(rel) || fails.failed(rel) {
                continue;
            }
            // Ours alone to write: no need to wait for a copy to settle.
            let done = read(&self.data.join(rel)).and_then(|b| self.send_head(rel, &b, sides));
            if fails.file(rel, done)?.is_some() {
                report.pushed.push(rel.clone());
            }
        }
        // The next month's, empty, long before it is needed: a provider may
        // take hours to list a new file, and shows at once what is added to
        // one it knows.
        if self.heads
            && let Some(last) = mine.iter().filter_map(|(r, _)| head::month(r)).max()
        {
            let next = head::head_rel(&device, head::next_month(last));
            // Made once where the listing may not show it yet.
            let made = self.shared.stale_lengths() && sides.seen.get(&next).is_some();
            if !sides.heads.contains_key(&next) && !made {
                let done = self.send_head(&next, b"", sides);
                fails.file(&next, done)?;
            }
        }
        Ok(())
    }

    /// Write the head `rel` on the shared side.
    fn send_head(&self, rel: &Path, text: &[u8], sides: &mut Sides) -> crate::Result<()> {
        let there = sides.heads.get(rel).copied().unwrap_or(0);
        let seen = sides.seen.get(rel).map_or(0, |(n, _)| n);
        let bytes = head::compress(text, there.max(seen))?;
        self.shared.write(&head::shared_rel(rel), &bytes)?;
        let n = bytes.len() as u64;
        sides.heads.insert(rel.to_path_buf(), n);
        sides.seen.set(rel, n, text.len() as u64);
        Ok(())
    }

    /// Each device makes its next month's head with the current one: when the
    /// last we have of another device has no next one, the listing is old.
    fn look_for_hidden(&self, sides: &Sides, report: &mut Report) {
        let mut last: BTreeMap<&Path, &PathBuf> = BTreeMap::new();
        for rel in sides.here.keys().filter(|r| head::is_head(r)) {
            if let Some(folder) = rel.parent().filter(|_| !self.is_own(rel)) {
                last.insert(folder, rel); // in order: the latest stays
            }
        }
        for (folder, rel) in last {
            let device = folder.file_name().unwrap_or_default().to_string_lossy();
            let month = head::month(rel).unwrap_or_default();
            let next = head::head_rel(&device, head::next_month(month));
            if !sides.heads.contains_key(&next) {
                report.hidden.push(next);
            }
        }
        // No head at all, here nor listed, of a device that wrote lately:
        // the listing is from before it had any (the devices of a journal
        // share the same way, so it has some). A device long gone, or never
        // updated, is not told about for ever.
        if !self.heads {
            return;
        }
        let mut wrote: BTreeMap<&Path, chrono::NaiveDate> = BTreeMap::new();
        for rel in sides.there.keys().filter(|r| !self.is_own(r)) {
            let folder = rel.parent().unwrap_or(rel);
            let day = crate::journal::day_of(&files::rel_text(rel));
            if let Some(day) = day {
                let last = wrote.entry(folder).or_insert(day);
                *last = day.max(*last);
            }
        }
        let since = Utc::now().date_naive() - chrono::Days::new(RECENT_DAYS);
        for (folder, day) in wrote {
            let known = |heads: &BTreeMap<PathBuf, u64>| !head::in_folder(heads, folder).is_empty();
            if day >= since && !known(&sides.here) && !known(&sides.heads) {
                let device = folder.file_name().unwrap_or_default().to_string_lossy();
                let month = day.year() as u32 * 100 + day.month();
                report.hidden.push(head::head_rel(&device, month));
            }
        }
    }

    /// Bring one head here, and repair the shared copy of another device's.
    /// Ours is only pushed after it was completed (`sync_heads`).
    fn take_head(
        &self,
        rel: &Path,
        own: bool,
        push: bool,
        sides: &mut Sides,
        report: &mut Report,
    ) -> crate::Result<()> {
        let sh = self.shared.as_ref();
        let path = self.data.join(rel);
        let here = sides.here.get(rel).copied();
        if !sides.heads.contains_key(rel) {
            if push && !own {
                let mine = read(&path)?;
                self.send_head(rel, &mine, sides)?;
                report.pushed.push(rel.to_path_buf());
            }
            return Ok(());
        }
        // The length listed may be old: the heads that may still grow are
        // read anyway.
        let growing = || {
            let folder = rel.parent().unwrap_or(rel);
            let have = head::in_folder(&sides.here, folder);
            let last = have.iter().filter_map(|(r, _)| head::month(r)).max();
            head::month(rel) >= last
        };
        if sides.in_step(rel) && (own || !sh.stale_lengths() || !growing()) {
            return Ok(());
        }
        let bytes = sh.read(&head::shared_rel(rel))?;
        let there = bytes.len() as u64;
        sides.heads.insert(rel.to_path_buf(), there);
        let (theirs, whole) = head::expand(&bytes);
        let mine = if here.is_some() {
            read(&path)?
        } else {
            Vec::new()
        };
        if whole && mine == theirs {
            sides.seen.set(rel, there, mine.len() as u64);
            return Ok(());
        }
        // Whether ours was once the whole shared one.
        let had = sides
            .seen
            .get(rel)
            .is_some_and(|(_, n)| n > 0 && mine.len() as u64 >= n);
        sides.seen.forget(rel);
        let new = if mine.starts_with(&theirs) || (!whole && had) {
            // Older, cut short or damaged there: ours goes again, once the
            // copy settled (the owner's: at the end of `sync_heads`).
            if own || !push || mine.is_empty() {
                return Ok(());
            }
            if sh.fresh(&head::shared_rel(rel)) {
                report.waiting += 1;
            } else {
                self.send_head(rel, &mine, sides)?;
                report.pushed.push(rel.to_path_buf());
            }
            return Ok(());
        } else if !whole && !own {
            // Not all here yet, or damaged: its owner or a later sync has it.
            report.waiting += 1;
            return Ok(());
        } else if !whole {
            // Reinstalled, and our former head is damaged: what can be read.
            head::merged(&mine, &theirs)
        } else if theirs.starts_with(&mine) {
            sides.seen.set(rel, there, theirs.len() as u64);
            theirs
        } else {
            // Two contents: the owner makes one of them (a reinstall that
            // wrote before it saw its former head); elsewhere the shared one
            // is taken, ours kept beside it when it has something more.
            head::forget();
            if own {
                head::merged(&theirs, &mine)
            } else {
                let lines: Lines = head::whole_lines(&theirs).map(<[u8]>::to_vec).collect();
                if !head::whole_lines(&mine).all(|l| lines.contains(l)) {
                    let kept = beside(rel, &mine);
                    write(&self.data, &self.data.join(&kept), &mine)?;
                    sides.here.insert(kept, mine.len() as u64);
                    report.diverged.push(rel.to_path_buf());
                }
                sides.seen.set(rel, there, theirs.len() as u64);
                theirs
            }
        };
        if new == mine {
            return Ok(());
        }
        let _own = self.guard(rel)?;
        write(&self.data, &path, &new)?;
        sides.here.insert(rel.to_path_buf(), new.len() as u64);
        report.pulled.push(rel.to_path_buf());
        Ok(())
    }

    /// Whether the heads of its folder, the same on both sides, hold every
    /// line of our file `rel`.
    fn held(&self, rel: &Path, sides: &Sides, held: &mut Held) -> bool {
        let (Some(len), Some(folder)) = (sides.here.get(rel), rel.parent()) else {
            return false;
        };
        let heads = head::in_folder(&sides.here, folder);
        if heads.is_empty() || heads.iter().any(|(h, _)| !sides.in_step(h)) {
            return false;
        }
        let path = self.data.join(rel);
        if let Some(known) = head::remembered(&path, *len, &heads) {
            return known;
        }
        let (Some(lines), Ok(bytes)) = (held.here(self, folder, &heads), read(&path)) else {
            return false;
        };
        let ok = head::holds(lines, rel, &bytes);
        head::remember(&path, bytes.len() as u64, &heads, ok);
        ok
    }

    /// File away what the heads hold on both sides — read again now —, each
    /// file kept in the attic first: from the shared side, once (a file that
    /// came back was put there by a device that needs it: left alone); then
    /// here, but for this device's own files, its detail: those go only when
    /// a verified pack here holds them.
    fn remove_held(
        &self,
        cover: &Coverage,
        sides: &mut Sides,
        held: &mut Held,
        fails: &mut Fails,
        report: &mut Report,
    ) -> crate::Result<()> {
        let rels: Vec<PathBuf> = sides
            .here
            .keys()
            .filter(|r| !head::is_head(r))
            .cloned()
            .collect();
        for rel in rels {
            if fails.failed(&rel) || !self.held(&rel, sides, held) {
                continue;
            }
            let done = self.remove_one_held(cover, &rel, sides, held, report);
            fails.file(&rel, done)?;
        }
        Ok(())
    }

    fn remove_one_held(
        &self,
        cover: &Coverage,
        rel: &Path,
        sides: &mut Sides,
        held: &mut Held,
        report: &mut Report,
    ) -> crate::Result<()> {
        let sh = self.shared.as_ref();
        let safe = self.the_safe();
        let Some(folder) = rel.parent() else {
            return Ok(());
        };
        let heads = head::in_folder(&sides.here, folder);
        let mut both = |bytes: &[u8]| {
            held.here(self, folder, &heads)
                .is_some_and(|l| head::holds(l, rel, bytes))
                && held
                    .there(self, folder, &heads)
                    .is_some_and(|l| head::holds(l, rel, bytes))
        };
        if sides.there.contains_key(rel) {
            if !sh.can_remove() || safe.attic().join(rel).exists() {
                return Ok(());
            }
            let gone = || sh.reachable().is_ok() && !sh.exists(rel);
            let bytes = match sh.read(rel) {
                Ok(b) => b,
                Err(_) if gone() => return Ok(()),
                Err(e) => return Err(e),
            };
            if !both(&bytes) {
                return Ok(());
            }
            safe.keep(rel, &bytes)?;
            match sh.remove(rel) {
                Ok(()) => {}
                Err(_) if gone() => return Ok(()),
                Err(e) => return Err(e),
            }
            sides.there.remove(rel);
            safe.trace(&[
                Trace::new(&self.via, "removed_there", &files::rel_text(rel))
                    .bytes(&bytes)
                    .note("heads"),
            ]);
            report.removed_there.push(rel.to_path_buf());
        }
        let own = self.is_own(rel);
        // A numbered head of 0.2 is no detail: the months' hold its lines.
        let detail = own && !head::is_numbered(rel);
        if detail && !cover.listed(rel, sides.here.get(rel).copied().unwrap_or(0)) {
            return Ok(());
        }
        let bytes = read(&self.data.join(rel))?;
        let packed = || {
            cover
                .holding(rel, &bytes)
                .into_iter()
                .any(|p| read(&self.data.join(p)).is_ok_and(|b| pack::verify(&b).is_some()))
        };
        if (detail && !packed()) || !both(&bytes) {
            return Ok(());
        }
        safe.keep(rel, &bytes)?;
        let _own = self.guard(rel)?;
        if std::fs::remove_file(self.data.join(rel)).is_err() {
            return Ok(());
        }
        sides.here.remove(rel);
        safe.trace(&[Trace::new(&self.via, "removed", &files::rel_text(rel))
            .bytes(&bytes)
            .note("heads")]);
        report.removed.push(rel.to_path_buf());
        Ok(())
    }

    /// One row of the table of §6, for the file `rel` whose lengths here and
    /// there are `lens`.
    fn copy_one(
        &self,
        rel: &Path,
        lens: (Option<u64>, Option<u64>),
        push: bool,
        sides: &mut Sides,
        report: &mut Report,
    ) -> crate::Result<()> {
        let (lr, sh) = (self.data.as_path(), self.shared.as_ref());
        let a = self.data.join(rel);
        match lens {
            (Some(n), None) if push => {
                sh.write(rel, &read(&a)?)?;
                sides.there.insert(rel.to_path_buf(), n);
                report.pushed.push(rel.to_path_buf());
            }
            (None, Some(_)) => {
                // Read first: the journal lock is never held while the shared side talks.
                let bytes = sh.read(rel)?;
                let _own = self.guard(rel)?;
                write(lr, &a, &bytes)?;
                sides.here.insert(rel.to_path_buf(), bytes.len() as u64);
                report.pulled.push(rel.to_path_buf());
            }
            (Some(x), Some(y)) if x != y => {
                let (mine, theirs) = (read(&a)?, sh.read(rel)?);
                if mine.starts_with(&theirs) {
                    if push {
                        if sh.fresh(rel) {
                            report.waiting += 1;
                        } else {
                            sh.write(rel, &mine)?;
                            sides.there.insert(rel.to_path_buf(), mine.len() as u64);
                            report.pushed.push(rel.to_path_buf());
                        }
                    }
                } else if theirs.starts_with(&mine) {
                    let _own = self.guard(rel)?;
                    write(lr, &a, &theirs)?;
                    sides.here.insert(rel.to_path_buf(), theirs.len() as u64);
                    report.pulled.push(rel.to_path_buf());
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
                    report.diverged.push(rel.to_path_buf());
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether the copy of `pack` on one side is whole and holds what it
    /// lists — read again now, whatever was checked before: a removal
    /// depends on it.
    fn verified_on(
        &self,
        pack: &Path,
        here: bool,
        memo: &mut BTreeMap<(PathBuf, bool), bool>,
    ) -> bool {
        if let Some(ok) = memo.get(&(pack.to_path_buf(), here)) {
            return *ok;
        }
        let bytes = if here {
            read(&self.data.join(pack)).ok()
        } else {
            self.shared.read(pack).ok()
        };
        let ok = bytes.is_some_and(|b| pack::verify(&b).is_some());
        memo.insert((pack.to_path_buf(), here), ok);
        ok
    }

    /// Remove the files a pack holds byte for byte, on each side, when that
    /// pack is verified on both sides (two whole copies of its events stay),
    /// each file kept in the attic first and traced (§18, §20). A store that
    /// cannot remove keeps them: they are not even read.
    fn remove_covered(
        &self,
        cover: &Coverage,
        sides: &Sides,
        push: bool,
        fails: &mut Fails,
        report: &mut Report,
    ) -> crate::Result<()> {
        let there_too = push && self.shared.can_remove();
        let mut memo = BTreeMap::new();
        let rels: BTreeSet<&PathBuf> = sides.here.keys().chain(sides.there.keys()).collect();
        for rel in rels {
            for here in [true, false] {
                let len = if here {
                    sides.here.get(rel)
                } else {
                    sides.there.get(rel)
                };
                if !len.is_some_and(|n| cover.listed(rel, *n))
                    || (!here && !there_too)
                    || fails.failed(rel)
                {
                    continue;
                }
                let done = self.remove_one(cover, rel, here, sides, &mut memo, report);
                fails.file(rel, done)?;
            }
        }
        Ok(())
    }

    /// Remove the covered file `rel` from one side, if a pack holding its
    /// bytes is verified on both.
    fn remove_one(
        &self,
        cover: &Coverage,
        rel: &Path,
        here: bool,
        sides: &Sides,
        memo: &mut BTreeMap<(PathBuf, bool), bool>,
        report: &mut Report,
    ) -> crate::Result<()> {
        let sh = self.shared.as_ref();
        // Another device may have removed it there since the listing: then
        // there is nothing left to do, and nothing wrong.
        let gone = || sh.reachable().is_ok() && !sh.exists(rel);
        let bytes = if here {
            read(&self.data.join(rel))?
        } else {
            match sh.read(rel) {
                Ok(bytes) => bytes,
                Err(_) if gone() => return Ok(()),
                Err(e) => return Err(e),
            }
        };
        let Some(pack) = cover.holding(rel, &bytes).into_iter().find(|p| {
            sides.here.contains_key(*p)
                && sides.there.contains_key(*p)
                && self.verified_on(p, true, memo)
                && self.verified_on(p, false, memo)
        }) else {
            return Ok(());
        };
        let safe = self.the_safe();
        safe.keep(rel, &bytes)?;
        let (action, list) = if here {
            let _own = self.guard(rel)?;
            if std::fs::remove_file(self.data.join(rel)).is_err() {
                return Ok(());
            }
            ("removed", &mut report.removed)
        } else {
            match sh.remove(rel) {
                Ok(()) => {}
                Err(_) if gone() => return Ok(()),
                Err(e) => return Err(e),
            }
            ("removed_there", &mut report.removed_there)
        };
        safe.trace(&[Trace::new(&self.via, action, &files::rel_text(rel))
            .bytes(&bytes)
            .note(files::rel_text(pack))]);
        list.push(rel.to_path_buf());
        Ok(())
    }

    /// Files on one side only, or different, without copying anything.
    pub fn compare(&self) -> Result<Compare, String> {
        self.reachable()?;
        let here = files::files(&self.data, None);
        let there = self.shared.files().map_err(|e| self.text(&e))?;
        let sides = Sides::new(here, there, self.seen());
        let mut held = Held::default();
        // What the heads carry is not missing there; an empty head, made
        // ahead of its month, is not missing here (§21).
        let heads_here = || sides.here.keys().filter(|k| head::is_head(k));
        let only_here = sides
            .here
            .keys()
            .filter(|k| !head::is_head(k) && !sides.there.contains_key(*k))
            .filter(|k| !(self.heads && self.held(k, &sides, &mut held)))
            .count()
            + heads_here()
                .filter(|k| !sides.heads.contains_key(*k))
                .count();
        let made_ahead = |k: &Path| sides.seen.get(k).is_some_and(|(_, n)| n == 0);
        let Sides { here, there, .. } = &sides;
        Ok(Compare {
            only_here,
            only_there: there.keys().filter(|k| !here.contains_key(*k)).count()
                + sides
                    .heads
                    .keys()
                    .filter(|k| !here.contains_key(*k) && !made_ahead(k))
                    .count(),
            differ: here
                .iter()
                .filter(|(k, n)| there.get(*k).is_some_and(|m| m != *n))
                .count()
                + heads_here()
                    .filter(|k| sides.heads.contains_key(*k) && !sides.in_step(k))
                    .count(),
        })
    }
}
