//! Heads (spec §21): what a device wrote, one file per month that only
//! grows — the only files of that device the others need to look at.
//!
//! `journal/<device>/head-<YYYYMM>.jsonl` holds the event lines of the
//! device's own files of that month, whole lines appended in the order they
//! were met. Only its device adds to a head. Here a head is plain text; on
//! the shared side it is compressed, `head-<YYYYMM>.jsonl.xz`: a sync app
//! sends a file whole at each change, and a journal repeats itself a lot.
//! The small files (one per write, §3) and the packs (§18) stay on their
//! device, as the detail a head can always be built from again.
//!
//! This module is the part without a shared side: names, lines, building,
//! compressing. The sync itself is in [`crate::mirror`] (`Mirror::heads`).

use crate::error::{Error, Result};
use crate::files::{self, JOURNAL_DIR};
use crate::pack;
use chrono::{Datelike, Utc};
use lzma_rust2::{XzOptions, XzReader, XzWriter};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The lines (events) of some files.
pub type Lines = HashSet<Vec<u8>>;

/// What a head's name ends with on the shared side, after its name here.
const XZ: &str = ".xz";

// ---------- Names ----------

fn digits(rel: &Path) -> Option<&str> {
    let name = rel.file_name()?.to_str()?;
    let n = name.strip_prefix("head-")?.strip_suffix(".jsonl")?;
    let plain = !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    (plain && rel.components().count() == 3).then_some(n)
}

/// The month of a head, `YYYYMM`: `journal/<device>/head-<YYYYMM>.jsonl` (a
/// kept or conflict copy of one is a plain file).
pub fn month(rel: &Path) -> Option<u32> {
    let n = digits(rel).filter(|n| n.len() == 6)?.parse().ok()?;
    (n >= 190_001 && (1..=12).contains(&(n % 100))).then_some(n)
}

pub fn is_head(rel: &Path) -> bool {
    month(rel).is_some()
}

/// A numbered head of version 0.2 (`head-0001.jsonl`): a plain file now,
/// whose lines go into the heads of the months.
pub(crate) fn is_numbered(rel: &Path) -> bool {
    digits(rel).is_some_and(|n| n.len() < 6)
}

/// `journal/<device>/head-<YYYYMM>.jsonl`.
pub fn head_rel(device: &str, month: u32) -> PathBuf {
    Path::new(JOURNAL_DIR)
        .join(device)
        .join(format!("head-{month:06}.jsonl"))
}

/// The month after `YYYYMM`.
pub fn next_month(month: u32) -> u32 {
    if month % 100 >= 12 {
        (month / 100 + 1) * 100 + 1
    } else {
        month + 1
    }
}

/// The name of the head `rel` on the shared side: `<rel>.xz`.
pub fn shared_rel(rel: &Path) -> PathBuf {
    let mut s = rel.as_os_str().to_os_string();
    s.push(XZ);
    s.into()
}

/// The head a shared file `rel` carries, if it is one.
pub fn of_shared(rel: &Path) -> Option<PathBuf> {
    let name = rel.file_name()?.to_str()?.strip_suffix(XZ)?;
    Some(rel.with_file_name(name)).filter(|r| is_head(r))
}

// ---------- Compressed ----------

/// `text` as an `.xz` file (LZMA2, preset 1: as quick as gzip, and more than
/// twice as small on a journal).
///
/// A sync tells that a head changed from its length, and two texts may well
/// compress to the same one. So the file is made longer (stream padding, 4
/// zero bytes at a time, at most 4 KiB): its length, in units of 4 bytes, is
/// the text's modulo 1024, and it is more than `beyond`, the length of the
/// content it replaces.
pub fn compress(text: &[u8], beyond: u64) -> Result<Vec<u8>> {
    let packed = (|| {
        let mut w = XzWriter::new(Vec::new(), XzOptions::with_preset(1))?;
        w.write_all(text)?;
        w.finish()
    })();
    let mut out = packed.map_err(|e| Error::Other(format!("xz: {e}")))?;
    if text.is_empty() {
        return Ok(out); // 32 bytes, as no other text gives
    }
    let mut units = out.len().div_ceil(4);
    // A much longer file there is no former head: not followed.
    let after = beyond as usize / 4 + 1;
    if after > units && after - units < 16 * 1024 {
        units = after;
    }
    units += (text.len() % 1024 + 1024 - units % 1024) % 1024;
    out.resize(units * 4, 0);
    Ok(out)
}

/// The text of an `.xz` file, and whether it is whole: cut short or damaged,
/// it gives what could be read before that.
pub fn expand(bytes: &[u8]) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let whole = !bytes.is_empty() && XzReader::new(bytes, true).read_to_end(&mut out).is_ok();
    (out, whole)
}

/// The heads last seen the same on both sides: head → (length there,
/// compressed; length here). Kept by the device beside its status, so that a
/// sync with nothing new opens none.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub(crate) struct Seen {
    /// The shared side this is about.
    pub folder: String,
    pub heads: BTreeMap<String, (u64, u64)>,
}

impl Seen {
    pub fn get(&self, rel: &Path) -> Option<(u64, u64)> {
        self.heads.get(&files::rel_text(rel)).copied()
    }
    pub fn set(&mut self, rel: &Path, there: u64, here: u64) {
        self.heads.insert(files::rel_text(rel), (there, here));
    }
    pub fn forget(&mut self, rel: &Path) {
        self.heads.remove(&files::rel_text(rel));
    }
}

// ---------- Lines ----------

/// The whole lines of `bytes` (each ended by `\n`; blank ones aside).
pub fn whole_lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split_inclusive(|b| *b == b'\n')
        .filter_map(|l| l.strip_suffix(b"\n"))
        .filter(|l| !l.trim_ascii().is_empty())
}

fn is_json(line: &[u8]) -> bool {
    serde_json::from_slice::<serde::de::IgnoredAny>(line).is_ok()
}

/// Whether `lines` hold every line of the journal file `rel` (a pack: of its
/// body). Never true of a file cut mid-line, nor of one without any line.
pub fn holds(lines: &Lines, rel: &Path, bytes: &[u8]) -> bool {
    let body = pack::body(rel, bytes);
    body.ends_with(b"\n")
        && whole_lines(&body).next().is_some()
        && whole_lines(&body).all(|l| lines.contains(l))
}

/// `base`, then the whole JSON lines of `more` it lacks: what the owner of a
/// head makes of two contents of it, so that nothing is lost and the copies
/// of `base` elsewhere are simply extended.
pub fn merged(base: &[u8], more: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    if !out.is_empty() && !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    let mut have: Lines = whole_lines(&out).map(<[u8]>::to_vec).collect();
    for l in whole_lines(more) {
        if !have.contains(l) && is_json(l) {
            have.insert(l.to_vec());
            out.extend_from_slice(l);
            out.push(b'\n');
        }
    }
    out
}

/// The heads among `files` in the folder of a device, with their lengths.
pub fn in_folder(files: &BTreeMap<PathBuf, u64>, folder: &Path) -> Vec<(PathBuf, u64)> {
    files
        .iter()
        .filter(|(r, _)| r.parent() == Some(folder) && is_head(r))
        .map(|(r, n)| (r.clone(), *n))
        .collect()
}

/// The lines of the `heads` of one device folder under `root`.
pub fn lines_of(root: &Path, heads: &[(PathBuf, u64)]) -> Result<Lines> {
    let mut out = Lines::new();
    for (rel, _) in heads {
        out.extend(whole_lines(&files::read(&root.join(rel))?).map(<[u8]>::to_vec));
    }
    Ok(out)
}

// ---------- Building ----------

/// The month a journal file's name starts with (`YYYYMMDDT…`).
fn month_of(rel: &str) -> Option<u32> {
    let name = rel.rsplit('/').next()?;
    let day = chrono::NaiveDate::parse_from_str(name.get(..8)?, "%Y%m%d").ok()?;
    u32::try_from(day.year())
        .ok()
        .map(|y| y * 100 + day.month())
}

/// The parts of a file by month: a pack holds files of several days.
fn parts(rel: &Path, bytes: &[u8], other: u32) -> Vec<(u32, Vec<u8>)> {
    if pack::is_pack(rel)
        && let Some(m) = pack::verify(bytes)
    {
        let body = pack::body(rel, bytes);
        let mut files = m.files;
        files.sort_by_key(|f| f.3);
        return files
            .iter()
            .map(|(name, len, _, at)| {
                // Verified: every entry is in the body.
                let part = body[*at as usize..(*at + *len) as usize].to_vec();
                (month_of(name).unwrap_or(other), part)
            })
            .collect();
    }
    let month = month_of(&files::rel_text(rel)).unwrap_or(other);
    vec![(month, pack::body(rel, bytes))]
}

/// Add to `device`'s heads under `root` every event line of its other files
/// they lack (JSON lines only), each to the head of the month of its file. A
/// file already known to be held is not read again. The caller holds the
/// journal lock. Returns the heads written, with their lengths.
pub fn build(root: &Path, device: &str) -> Result<Vec<(PathBuf, u64)>> {
    let own = pack::own_files(root, device);
    let folder = Path::new(JOURNAL_DIR).join(device);
    let before = in_folder(&own, &folder);
    let mut new: Vec<(&PathBuf, u64)> = own
        .iter()
        .filter(|(r, _)| !is_head(r))
        .filter(|(r, n)| remembered(&root.join(r), **n, &before) != Some(true))
        .map(|(r, n)| (r, *n))
        .collect();
    if new.is_empty() {
        return Ok(Vec::new());
    }
    // The numbered heads last: the lines the other files have get their month.
    new.sort_by_key(|(r, _)| is_numbered(r));
    let mut have = lines_of(root, &before)?;
    let now = Utc::now();
    let this_month = now.year() as u32 * 100 + now.month();
    let mut added: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
    let mut whole = Vec::new();
    for (rel, len) in new {
        let bytes = files::read(&root.join(rel))?;
        for (month, part) in parts(rel, &bytes, this_month) {
            for line in whole_lines(&part) {
                if have.contains(line) || !is_json(line) {
                    continue;
                }
                have.insert(line.to_vec());
                let to = added.entry(month).or_default();
                to.extend_from_slice(line);
                to.push(b'\n');
            }
        }
        whole.push((rel, len, holds(&have, rel, &bytes)));
    }
    let mut written = Vec::new();
    for (month, more) in added {
        let rel = head_rel(device, month);
        let path = root.join(&rel);
        let mut head = if own.contains_key(&rel) {
            files::read(&path)?
        } else {
            Vec::new()
        };
        if !head.is_empty() && !head.ends_with(b"\n") {
            head.push(b'\n');
        }
        head.extend_from_slice(&more);
        files::write(root, &path, &head)?;
        written.push((rel, head.len() as u64));
    }
    let after = in_folder(&pack::own_files(root, device), &folder);
    for (rel, len, held) in whole {
        remember(&root.join(rel), len, &after, held);
    }
    Ok(written)
}

type HeldAt = (u64, bool, Vec<(PathBuf, u64)>);

/// File → its length, whether the heads held it, and those heads then.
static HELD: Mutex<BTreeMap<PathBuf, HeldAt>> = Mutex::new(BTreeMap::new());

/// What is remembered of `path` (`len` bytes), given the `heads` of its
/// folder now: heads only grow, so what they held they still hold; what they
/// did not hold, they may once they changed. Never relied on to remove.
pub(crate) fn remembered(path: &Path, len: u64, heads: &[(PathBuf, u64)]) -> Option<bool> {
    let memo = HELD.lock().ok()?;
    let (n, held, then) = memo.get(path)?;
    let same = if *held {
        then.iter()
            .all(|(h, l)| heads.iter().any(|(r, m)| r == h && m >= l))
    } else {
        then == heads
    };
    (*n == len && same).then_some(*held)
}

pub(crate) fn remember(path: &Path, len: u64, heads: &[(PathBuf, u64)], held: bool) {
    if let Ok(mut memo) = HELD.lock() {
        if memo.len() >= 16_384 {
            memo.clear();
        }
        memo.insert(path.to_path_buf(), (len, held, heads.to_vec()));
    }
}

/// A head was replaced by another content: what it held must be looked at again.
pub(crate) fn forget() {
    if let Ok(mut memo) = HELD.lock() {
        memo.clear();
    }
}
