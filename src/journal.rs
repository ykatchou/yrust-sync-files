//! The journal itself (spec §3, §5, §8, §18, §19): an app's events as JSON
//! lines, one new file per write in the writing device's own folder,
//! `journal/<device>/<YYYYMMDDTHHMMSSmmmZ>-<last seq:06>.jsonl`, never changed
//! afterwards. This module writes and reads those files; what an event means
//! stays the app's — it only needs each event's `id` (and, when a file's
//! name does not say it, `device` and `seq`).
//!
//! - [`Journal::append`]: one batch, under the journal lock, numbered after
//!   the device's last `seq`, written whole (temporary name, fsync, rename);
//! - [`Journal::read`]: the tolerant reader — every journal file, the first
//!   event of each id, bad lines reported, an unterminated last line (a
//!   write in progress) ignored, packs read through their body — through
//!   the local cache when the app gives one;
//! - [`Journal::pack`]: the device's files of past days gathered into
//!   packs — one per day, then one per month once the whole month is more
//!   than 30 days old —, verified, traced; the files stay until a sync finds
//!   the pack verified on both sides (§18) — they go to the attic then (§20).

use crate::error::{Error, Result};
use crate::files::{self, JOURNAL_DIR};
use crate::lock::DirLock;
use crate::mirror::Own;
use crate::pack;
use crate::safe::{Safe, Trace};
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The journal lock's usual name (in the device's local folder).
pub const LOCK: &str = "journal.lock";

/// Something odd met while reading (shown by a check, never fatal).
#[derive(Clone, Debug, PartialEq)]
pub struct Issue {
    pub file: PathBuf,
    /// Line number in the file (1-based; 0: the whole file).
    pub line: usize,
    pub what: String,
}

/// What [`Journal::read`] found.
#[derive(Clone, Debug)]
pub struct Read<E> {
    /// The first event of each id, in file order (sort them for a replay).
    pub events: Vec<E>,
    pub issues: Vec<Issue>,
}

/// When [`Journal::pack`] gathers files (§18): one pack per past day, then
/// one per month once the month's last day is more than `daily_days` old.
#[derive(Clone, Debug)]
pub struct Policy {
    /// A file younger than this is left alone (still travelling).
    pub min_age: Duration,
    /// A past day gets a pack; a month whose every day is older than this
    /// many days gets one pack — made once, not day after day.
    pub daily_days: u32,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            min_age: Duration::from_secs(3600),
            daily_days: 30,
        }
    }
}

/// What a file of a device's folder goes into (§18).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Period {
    Day(chrono::NaiveDate),
    /// Year, month.
    Month(i32, u32),
}

/// The last day of the month of `day`.
fn month_end(day: chrono::NaiveDate) -> chrono::NaiveDate {
    use chrono::Datelike;
    let (y, m) = (day.year(), day.month());
    let next = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    chrono::NaiveDate::from_ymd_opt(next.0, next.1, 1)
        .and_then(|d| d.pred_opt())
        .unwrap_or(day)
}

/// The UTC day a journal file's name starts with (`YYYYMMDDT…`).
pub(crate) fn day_of(rel: &str) -> Option<chrono::NaiveDate> {
    let name = rel.rsplit('/').next()?;
    chrono::NaiveDate::parse_from_str(name.get(..8)?, "%Y%m%d").ok()
}

/// What numbers an event.
#[derive(serde::Deserialize)]
struct Numbered<'a> {
    #[serde(borrow)]
    device: std::borrow::Cow<'a, str>,
    seq: u64,
}

/// A device's journal: the data folder holding `journal/`, and where its lock
/// (and optionally its read cache) live — the device's local folder.
#[derive(Clone, Debug)]
pub struct Journal {
    root: PathBuf,
    lock_dir: PathBuf,
    lock_name: String,
    cache: Option<PathBuf>,
    safe: Option<Safe>,
}

impl Journal {
    pub fn new(root: impl Into<PathBuf>, lock_dir: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            lock_dir: lock_dir.into(),
            lock_name: LOCK.into(),
            cache: None,
            safe: None,
        }
    }

    /// Another name for the journal lock.
    pub fn lock_name(mut self, name: impl Into<String>) -> Self {
        self.lock_name = name.into();
        self
    }

    /// Read through a cache file of the device (spec §19), e.g. `<local>/journal.cache`.
    pub fn cache(mut self, file: impl Into<PathBuf>) -> Self {
        self.cache = Some(file.into());
        self
    }

    /// Where the packs written are traced (default: the lock's folder) —
    /// the device's safe, the one its syncs use ([`crate::Mirror::safe`]).
    pub fn safe(mut self, safe: Safe) -> Self {
        self.safe = Some(safe);
        self
    }

    /// The trace of this device's packs.
    pub fn the_safe(&self) -> Safe {
        self.safe
            .clone()
            .unwrap_or_else(|| Safe::new(&self.lock_dir))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `device`'s own folder and this journal's lock, for a [`crate::Mirror`]
    /// or [`crate::sync_remote`]: a file brought into it waits for the writer.
    pub fn own(&self, device: &str) -> Own {
        Own::new(device, &self.lock_dir, &self.lock_name)
    }

    fn lock(&self) -> Result<DirLock> {
        DirLock::exclusive(&self.lock_dir, &self.lock_name)
            .map_err(|e| Error::Other(format!("{}: {e}", self.lock_dir.display())))
    }

    // ---------- Writing ----------

    /// Write one batch of `count` events of `device` as a new file. `lines`
    /// gets the first `seq` to give and the batch's time, and returns the
    /// events serialized (one JSON object per line, each ending in `\n`)
    /// with whatever the app wants back.
    pub fn append<T>(
        &self,
        device: &str,
        count: usize,
        lines: impl FnOnce(u64, DateTime<Utc>) -> std::result::Result<(String, T), String>,
    ) -> Result<T> {
        if !valid_device(device) {
            return Err(Error::Other(format!("invalid device id: {device}")));
        }
        let _lock = self.lock()?;
        let first = self.last_seq(device) + 1;
        let now = Utc::now();
        let (text, back) = lines(first, now).map_err(Error::Other)?;
        if count == 0 {
            return Ok(back);
        }
        let last = first + count as u64 - 1;
        let path = self.root.join(batch_rel(device, now, last));
        if path.exists() {
            return Err(Error::Other(format!(
                "journal file already exists: {}",
                path.display()
            )));
        }
        files::write_atomic(&path, text.as_bytes())
            .map_err(|e| Error::Other(format!("{}: {e}", path.display())))?;
        Ok(back)
    }

    /// The highest `seq` `device` wrote: from its file names (batches, kept
    /// copies, packs), else from the events of files named otherwise.
    pub fn last_seq(&self, device: &str) -> u64 {
        let dir = self.root.join(JOURNAL_DIR).join(device);
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return 0;
        };
        let mut max = 0;
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(s) = seq_of_name(&name).or_else(|| pack::seq_of_pack(&name)) {
                max = max.max(s);
                continue;
            }
            if !name.ends_with(".jsonl") || name.starts_with('.') {
                continue;
            }
            let Ok(bytes) = std::fs::read(e.path()) else {
                continue;
            };
            for line in String::from_utf8_lossy(&bytes).lines() {
                // Only what is needed: a head (§21) may be long.
                if let Ok(e) = serde_json::from_str::<Numbered>(line)
                    && e.device == device
                {
                    max = max.max(e.seq);
                }
            }
        }
        max
    }

    // ---------- Reading ----------

    /// Every event (the first of each id, `id` telling it), tolerant (§3).
    pub fn read<E: DeserializeOwned>(&self, id: impl Fn(&E) -> &str) -> Read<E> {
        let mut out = Read {
            events: Vec::new(),
            issues: Vec::new(),
        };
        let mut seen: HashSet<String> = HashSet::new();
        for (rel, bytes) in crate::cache::read_files(&self.root, self.cache.as_deref()) {
            let file = self.root.join(&rel);
            let offset = usize::from(pack::is_pack(&rel) && pack::manifest(&bytes).is_some());
            let body = pack::body(&rel, &bytes);
            let text = String::from_utf8_lossy(&body);
            let complete = text.ends_with('\n');
            let lines: Vec<&str> = text.split('\n').collect();
            let last = lines.len().saturating_sub(1);
            for (i, line) in lines.iter().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<E>(line) {
                    Ok(e) => {
                        if seen.insert(id(&e).to_string()) {
                            out.events.push(e);
                        }
                    }
                    // The unterminated last line of a file is a write in progress.
                    Err(_) if i == last && !complete => {}
                    Err(err) => out.issues.push(Issue {
                        file: file.clone(),
                        line: i + 1 + offset,
                        what: format!("unreadable line: {err}"),
                    }),
                }
            }
        }
        out
    }

    /// The journal files and their lengths, summed up: changes when a file
    /// comes, grows or goes (a re-read is due).
    pub fn signature(&self) -> u64 {
        files::files(&self.root, None)
            .iter()
            .fold(0u64, |acc, (rel, len)| {
                acc.wrapping_mul(1_000_003).wrapping_add(*len)
                    ^ files::fnv64(files::rel_text(rel).as_bytes())
            })
    }

    // ---------- Packs ----------

    /// Gather `device`'s files of past days into packs (§18): one per day,
    /// then one per month once its last day is more than
    /// `policy.daily_days` old — each new pack holding every file and pack
    /// of its period not yet held by one, so it covers them all. Under the journal lock; each pack is
    /// verified as built and as written, and traced. Nothing is removed
    /// here: a sync removes the covered files once the pack is verified on
    /// both sides. Returns the packs written.
    pub fn pack(&self, device: &str, policy: &Policy) -> Result<Vec<PathBuf>> {
        self.pack_at(device, policy, SystemTime::now())
    }

    /// [`Journal::pack`] as if it were `now`.
    pub fn pack_at(&self, device: &str, policy: &Policy, now: SystemTime) -> Result<Vec<PathBuf>> {
        if !valid_device(device) {
            return Err(Error::Other(format!("invalid device id: {device}")));
        }
        let _lock = self.lock()?;
        let today = DateTime::<Utc>::from(now).date_naive();
        let own = pack::own_files(&self.root, device);
        // The packs first: what they hold is not gathered again.
        let mut cover = pack::Coverage::default();
        let mut pack_bytes = Vec::new();
        for rel in own.keys().filter(|r| pack::is_pack(r)) {
            let bytes = files::read(&self.root.join(rel))?;
            if cover.add(rel, &bytes) {
                pack_bytes.push((rel.clone(), bytes));
            }
        }
        let period = |days: &[chrono::NaiveDate]| -> Option<Period> {
            let (first, last) = (*days.iter().min()?, *days.iter().max()?);
            if last >= today {
                return None; // the day is not over
            }
            // A month's pack is made once: when the whole month is old enough
            // (made as each day got old, it was written again day after day,
            // each former one going to the attic).
            if (today - month_end(last)).num_days() > i64::from(policy.daily_days) {
                use chrono::Datelike;
                Some(Period::Month(last.year(), last.month()))
            } else {
                // A pack of several days (made before) waits for its month.
                (first == last).then_some(Period::Day(last))
            }
        };
        let mut groups: std::collections::BTreeMap<Period, Vec<(PathBuf, Vec<u8>)>> =
            Default::default();
        for (rel, bytes) in pack_bytes {
            if !cover.holding(&rel, &bytes).is_empty() {
                continue; // superseded
            }
            let m = pack::manifest(&bytes).expect("verified").0;
            let days: Option<Vec<_>> = m.files.iter().map(|(r, ..)| day_of(r)).collect();
            if let Some(p) = days.as_deref().and_then(period) {
                groups.entry(p).or_default().push((rel, bytes));
            }
        }
        let old = |rel: &PathBuf| {
            std::fs::metadata(self.root.join(rel))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|age| age >= policy.min_age)
        };
        for rel in own.keys().filter(|r| !pack::is_pack(r)) {
            let Some(p) = day_of(&files::rel_text(rel)).and_then(|d| period(&[d])) else {
                continue;
            };
            if !old(rel) {
                continue;
            }
            let bytes = files::read(&self.root.join(rel))?;
            // Whole lines only (a file cut short is left as it is), and not
            // one a pack holds already.
            if bytes.ends_with(b"\n") && cover.holding(rel, &bytes).is_empty() {
                groups.entry(p).or_default().push((rel.clone(), bytes));
            }
        }
        let mut written = Vec::new();
        for (_, mut sources) in groups {
            if sources.len() < 2 {
                continue; // one file for its period already
            }
            sources.sort_by(|a, b| a.0.cmp(&b.0));
            if let Some(path) = self.write_pack(device, &sources)? {
                written.push(path);
            }
        }
        Ok(written)
    }

    /// One pack of `sources`, written, read back and traced.
    fn write_pack(&self, device: &str, sources: &[(PathBuf, Vec<u8>)]) -> Result<Option<PathBuf>> {
        let last_seq = sources
            .iter()
            .map(|(rel, bytes)| self.seq_in(device, rel, bytes))
            .max()
            .unwrap_or(0);
        let (name, bytes) = pack::build(device, last_seq, sources);
        if pack::verify(&bytes).is_none() {
            return Err(Error::Other(format!("{name}: built wrong")));
        }
        let rel = Path::new(JOURNAL_DIR).join(device).join(&name);
        let path = self.root.join(&rel);
        if path.exists() {
            return Ok(None);
        }
        files::write_atomic(&path, &bytes)
            .map_err(|e| Error::Other(format!("{}: {e}", path.display())))?;
        if files::read(&path)? != bytes {
            let _ = std::fs::remove_file(&path);
            return Err(Error::Other(format!(
                "{}: not written as built",
                path.display()
            )));
        }
        let mut trace = vec![
            Trace::new("pack", "packed", &files::rel_text(&rel))
                .bytes(&bytes)
                .note(format!("{} files", sources.len())),
        ];
        trace.extend(sources.iter().map(|(r, b)| {
            Trace::new("pack", "covered", &files::rel_text(r))
                .bytes(b)
                .note(name.clone())
        }));
        self.the_safe().trace(&trace);
        Ok(Some(path))
    }

    /// The highest `seq` of `device` a file holds.
    fn seq_in(&self, device: &str, rel: &Path, bytes: &[u8]) -> u64 {
        let name = rel
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if let Some(s) = seq_of_name(&name) {
            return s;
        }
        if let Some((m, _)) = pack::manifest(bytes) {
            return m.last_seq;
        }
        String::from_utf8_lossy(bytes)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v.get("device").and_then(|d| d.as_str()) == Some(device))
            .filter_map(|v| v.get("seq").and_then(|s| s.as_u64()))
            .max()
            .unwrap_or(0)
    }
}

/// `journal/<device>/<YYYYMMDDTHHMMSSmmmZ>-<last seq:06>.jsonl`.
pub fn batch_rel(device: &str, ts: DateTime<Utc>, last_seq: u64) -> PathBuf {
    Path::new(JOURNAL_DIR).join(device).join(format!(
        "{}-{last_seq:06}.jsonl",
        ts.format("%Y%m%dT%H%M%S%3fZ")
    ))
}

/// The last `seq` of a batch file from its name (`<time>-<seq>.jsonl`, or a
/// kept copy `<time>-<seq>~<hash>.jsonl`).
pub fn seq_of_name(name: &str) -> Option<u64> {
    let stem = name.strip_suffix(".jsonl")?;
    let stem = stem.split('~').next()?;
    let (ts, seq) = stem.rsplit_once('-')?;
    (ts.len() == 19 && ts.ends_with('Z')).then_some(())?;
    seq.parse().ok()
}

/// A device id usable as a folder name: letters, digits, `-`, `_`, `.`, not
/// starting with `.`, at most 64 characters.
pub fn valid_device(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}
