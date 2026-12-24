//! Heads (spec §21): what a device wrote, gathered into a few files that only
//! grow — the only files of that device the others need to look at.
//!
//! `journal/<device>/head-<n:04>.jsonl` holds the event lines of the device's
//! own files, whole lines appended in the order they were met. Only its
//! device adds to a head; once past [`HEAD_MAX`] the next number starts, so a
//! write never sends more than that again. The small files (one per write,
//! §3) and the packs (§18) stay on their device, as the detail a head can
//! always be built from again: a sync does not push a file whose every line
//! the heads of its folder hold on both sides.
//!
//! This module is the part without a shared side: names, lines, building.
//! The sync itself is in [`crate::mirror`] (`Mirror::heads`).

use crate::error::Result;
use crate::files::{self, JOURNAL_DIR};
use crate::pack;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A head this long is left as it is: the next lines start another one.
pub const HEAD_MAX: usize = 512 * 1024;

/// The lines (events) of some files.
pub type Lines = HashSet<Vec<u8>>;

/// The number of a head: `journal/<device>/head-<digits>.jsonl` (a kept or
/// conflict copy of one is a plain file).
pub fn number(rel: &Path) -> Option<u32> {
    let name = rel.file_name()?.to_str()?;
    let n = name.strip_prefix("head-")?.strip_suffix(".jsonl")?;
    let plain = n.len() >= 4 && n.bytes().all(|b| b.is_ascii_digit());
    (plain && rel.components().count() == 3).then(|| n.parse().ok())?
}

pub fn is_head(rel: &Path) -> bool {
    number(rel).is_some()
}

/// `journal/<device>/head-<n:04>.jsonl`.
pub fn head_rel(device: &str, n: u32) -> PathBuf {
    Path::new(JOURNAL_DIR)
        .join(device)
        .join(format!("head-{n:04}.jsonl"))
}

/// The whole lines of `bytes` (each ended by `\n`; blank ones aside).
pub fn whole_lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split_inclusive(|b| *b == b'\n')
        .filter_map(|l| l.strip_suffix(b"\n"))
        .filter(|l| !l.trim_ascii().is_empty())
}

/// Whether `lines` hold every line of the journal file `rel` (a pack: of its
/// body). Never true of a file cut mid-line, nor of one without any line.
pub fn holds(lines: &Lines, rel: &Path, bytes: &[u8]) -> bool {
    let body = pack::body(rel, bytes);
    body.ends_with(b"\n")
        && whole_lines(&body).next().is_some()
        && whole_lines(&body).all(|l| lines.contains(l))
}

/// `base`, then the whole lines of `more` it lacks: what the owner of a head
/// makes of two contents of it, so that nothing is lost and the copies of
/// `base` elsewhere are simply extended.
pub fn merged(base: &[u8], more: &[u8]) -> Vec<u8> {
    let mut out = base.to_vec();
    if !out.is_empty() && !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    let mut have: Lines = whole_lines(&out).map(<[u8]>::to_vec).collect();
    for l in whole_lines(more) {
        if have.insert(l.to_vec()) {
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

/// Data folder and device → their files when the heads were last found
/// complete, so that a sync every few seconds does not read them again.
static BUILT: Mutex<BTreeMap<PathBuf, BTreeMap<PathBuf, u64>>> = Mutex::new(BTreeMap::new());

/// Add to `device`'s heads under `root` every event line of its other files
/// they lack (JSON lines only). `taken` is the highest head number known on
/// the shared side. The caller holds the journal lock. Returns the heads
/// written, with their lengths.
pub fn build(root: &Path, device: &str, taken: u32) -> Result<Vec<(PathBuf, u64)>> {
    let own = pack::own_files(root, device);
    let key = root.join(device);
    if BUILT.lock().is_ok_and(|b| b.get(&key) == Some(&own)) {
        return Ok(Vec::new());
    }
    let mut have = Lines::new();
    let mut last: Option<(u32, Vec<u8>)> = None;
    for rel in own.keys() {
        let Some(n) = number(rel) else { continue };
        let bytes = files::read(&root.join(rel))?;
        have.extend(whole_lines(&bytes).map(<[u8]>::to_vec));
        if last.as_ref().is_none_or(|(m, _)| n > *m) {
            last = Some((n, bytes));
        }
    }
    let mut top = last.as_ref().map_or(0, |(n, _)| *n).max(taken);
    // The head being filled, and whether it changed.
    let (mut n, mut head) = last.unwrap_or_else(|| {
        top += 1;
        (top, Vec::new())
    });
    let mut dirty = false;
    let mut written = Vec::new();
    let save = |n: u32, bytes: &[u8]| -> Result<(PathBuf, u64)> {
        let rel = head_rel(device, n);
        files::write(root, &root.join(&rel), bytes)?;
        Ok((rel, bytes.len() as u64))
    };
    for rel in own.keys().filter(|r| !is_head(r)) {
        let bytes = files::read(&root.join(rel))?;
        for line in whole_lines(&pack::body(rel, &bytes)) {
            if have.contains(line) || serde_json::from_slice::<serde::de::IgnoredAny>(line).is_err()
            {
                continue;
            }
            // A head cut mid-line is not added to: another one starts.
            let torn = !head.is_empty() && !head.ends_with(b"\n");
            if torn || (!head.is_empty() && head.len() + line.len() >= HEAD_MAX) {
                if dirty {
                    written.push(save(n, &head)?);
                }
                top += 1;
                (n, head) = (top, Vec::new());
            }
            head.extend_from_slice(line);
            head.push(b'\n');
            have.insert(line.to_vec());
            dirty = true;
        }
    }
    if dirty {
        written.push(save(n, &head)?);
    }
    if let Ok(mut b) = BUILT.lock() {
        b.insert(key, pack::own_files(root, device));
    }
    Ok(written)
}

/// The lines of every head of `folder` (`journal/<device>`) under `root`.
pub fn lines_of(root: &Path, heads: &[(PathBuf, u64)]) -> Result<Lines> {
    let mut out = Lines::new();
    for (rel, _) in heads {
        out.extend(whole_lines(&files::read(&root.join(rel))?).map(<[u8]>::to_vec));
    }
    Ok(out)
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
    if let Ok(mut b) = BUILT.lock() {
        b.clear();
    }
}
