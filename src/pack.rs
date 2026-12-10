//! Packs (spec §18): a device gathers its own older journal files into one
//! file, so that the number of files — what every load, signature and sync
//! listing costs — stops growing with every write.
//!
//! A pack is a journal file of its device's folder named
//! `pack-<last seq:06>-<hash8>.jsonl`. Its first line is a manifest,
//! `{"pack":1,"device":…,"last_seq":…,"len":…,"files":[[rel,len,hash64,offset],…]}`;
//! the rest (its *body*, `len` bytes) is the content of the files it covers,
//! one after the other: the bytes of `rel` are `body[offset..offset+len]`,
//! whose FNV-1a 64 hash is `hash64`.
//!
//! A pack is **verified** when its length is the manifest line + `len` and
//! every entry's slice of the body has the entry's hash: then the pack really
//! holds every file it lists, byte for byte. Nothing is ever removed on the
//! word of a pack that is not verified.
//!
//! A file is **covered** when a verified pack of its own folder
//! (`journal/<device>/`) lists its name, length and hash — an entry naming a
//! file of another folder covers nothing; a pack is covered (*superseded*)
//! when another verified pack of its folder lists every file it lists (a
//! merge), the larger one — or, both listing the same, the one with the
//! greater name. A sync does not copy covered files (the
//! pack carries them), and removes a covered file from a side only when the
//! covering pack is verified on *both* sides — two whole copies of its events
//! remain — after keeping it in the device's attic ([`crate::safe`]).
//! Merging packs keeps every entry they listed (offsets moved), so a device
//! that never saw an older pack still finds its files covered by the newer one.

use crate::files::{self, JOURNAL_DIR, hash64};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// A file a pack holds: path relative to the root, length, FNV-1a 64 hash,
/// offset in the body.
pub type Entry = (String, u64, String, u64);

/// The manifest of a pack (its first line).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Manifest {
    /// Format version (1).
    pub pack: u32,
    pub device: String,
    /// The highest `seq` of the events it holds (its name says it too).
    pub last_seq: u64,
    /// Length of the body, after the manifest line.
    pub len: u64,
    pub files: Vec<Entry>,
}

/// Whether `rel` names a pack: `journal/<device>/pack-….jsonl`.
pub fn is_pack(rel: &Path) -> bool {
    rel.file_name()
        .map(|n| n.to_string_lossy())
        .is_some_and(|n| n.starts_with("pack-") && n.ends_with(".jsonl"))
}

/// The name of a pack: `pack-<last seq:06>-<hash8 of the body>.jsonl`.
pub fn pack_name(last_seq: u64, body: &[u8]) -> String {
    format!("pack-{last_seq:06}-{}.jsonl", files::short_hash(body))
}

/// The `seq` a pack's name carries.
pub fn seq_of_pack(name: &str) -> Option<u64> {
    name.strip_prefix("pack-")?.split('-').next()?.parse().ok()
}

/// The manifest of a pack's bytes, and where its body starts. `None` when
/// the bytes are not a pack (or its first line is not complete yet).
pub fn manifest(bytes: &[u8]) -> Option<(Manifest, usize)> {
    let end = bytes.iter().position(|b| *b == b'\n')?;
    let m: Manifest = serde_json::from_slice(&bytes[..end]).ok()?;
    (m.pack == 1).then_some((m, end + 1))
}

/// The manifest of a whole pack whose every entry is in its body, byte for
/// byte; `None` otherwise (incomplete, damaged, not a pack).
pub fn verify(bytes: &[u8]) -> Option<Manifest> {
    let (m, start) = manifest(bytes)?;
    // The numbers of a manifest are untrusted: none may overflow.
    let end = usize::try_from(m.len)
        .ok()
        .and_then(|len| start.checked_add(len));
    if end != Some(bytes.len()) {
        return None;
    }
    let body = &bytes[start..];
    let ok = m.files.iter().all(|(_, len, hash, off)| {
        let span = off
            .checked_add(*len)
            .and_then(|e| Some((usize::try_from(*off).ok()?, usize::try_from(e).ok()?)));
        span.is_some_and(|(a, b)| b <= body.len() && hash64(&body[a..b]) == *hash)
    });
    ok.then_some(m)
}

/// What a copy of a pack is worth.
#[derive(Clone, Debug, PartialEq)]
pub enum Check {
    /// Whole, and holding every file it lists ([`verify`]).
    Verified(Arc<Manifest>),
    /// As long as its manifest says, but not holding what it lists.
    Damaged,
    /// Not a pack, or not whole (being written, cut short).
    Partial,
}

/// Check the bytes of a pack's copy.
pub fn check(bytes: &[u8]) -> Check {
    if let Some(m) = verify(bytes) {
        return Check::Verified(Arc::new(m));
    }
    let whole = manifest(bytes)
        .is_some_and(|(m, at)| (at as u64).checked_add(m.len) == Some(bytes.len() as u64));
    if whole {
        Check::Damaged
    } else {
        Check::Partial
    }
}

/// A file changed less than this ago is checked again each time: its length
/// and time may not tell yet that it changed.
const SETTLED: Duration = Duration::from_secs(2);
/// The checks remembered at most (then forgotten, and made again).
const MEMO_MAX: usize = 4096;

type Stamp = (u64, SystemTime);

/// The checks made in this process: path → (length, time of the file, check).
static MEMO: Mutex<BTreeMap<PathBuf, (Stamp, Check)>> = Mutex::new(BTreeMap::new());

fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// [`check`] a pack of the device's own data folder. A pack is read and
/// hashed once per process: the check is remembered for as long as the
/// file keeps its length and time (a pack is written whole, once), so a sync
/// every few seconds does not read every pack every time. Never used to
/// remove anything: a removal reads the pack again, on both sides (§18).
pub fn check_file(path: &Path) -> crate::Result<Check> {
    let before = stamp(path);
    if let Some(at) = before
        && let Ok(memo) = MEMO.lock()
        && let Some((was, c)) = memo.get(path)
        && *was == at
    {
        return Ok(c.clone());
    }
    let bytes = files::read(path)?;
    let c = check(&bytes);
    if let Some(at) = before
        && stamp(path) == before
        && at.0 == bytes.len() as u64
        && SystemTime::now()
            .duration_since(at.1)
            .is_ok_and(|age| age >= SETTLED)
        && let Ok(mut memo) = MEMO.lock()
    {
        if memo.len() >= MEMO_MAX {
            memo.clear();
        }
        memo.insert(path.to_path_buf(), (at, c.clone()));
    }
    Ok(c)
}

/// The bytes of a pack's events (the manifest line left out), or the bytes
/// themselves for any other file: what a reader parses.
pub fn body(rel: &Path, bytes: &[u8]) -> Vec<u8> {
    if is_pack(rel)
        && let Some((_, start)) = manifest(bytes)
    {
        return bytes[start..].to_vec();
    }
    bytes.to_vec()
}

/// Build a pack from files of one device: `(rel, bytes)` in name order; a
/// pack among them gives its body and its entries. Returns the name and the
/// whole bytes (manifest line + body).
pub fn build(device: &str, last_seq: u64, sources: &[(PathBuf, Vec<u8>)]) -> (String, Vec<u8>) {
    let mut body = Vec::new();
    let mut entries: Vec<Entry> = Vec::new();
    for (rel, bytes) in sources {
        let at = body.len() as u64;
        match manifest(bytes).filter(|_| is_pack(rel)) {
            Some((m, start)) => {
                body.extend_from_slice(&bytes[start..]);
                entries.extend(m.files.into_iter().map(|(r, l, h, o)| (r, l, h, o + at)));
            }
            None => {
                body.extend_from_slice(bytes);
                entries.push((files::rel_text(rel), bytes.len() as u64, hash64(bytes), at));
            }
        }
    }
    entries.sort();
    entries.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1 && a.2 == b.2);
    let m = Manifest {
        pack: 1,
        device: device.into(),
        last_seq,
        len: body.len() as u64,
        files: entries,
    };
    let mut out = serde_json::to_vec(&m).expect("a manifest serializes");
    out.push(b'\n');
    out.extend_from_slice(&body);
    (pack_name(last_seq, &body), out)
}

type Key = (String, u64, String);

/// The verified packs met in a sync, and the files they cover.
#[derive(Default, Debug)]
pub struct Coverage {
    /// Covered file → (length, hash, pack).
    covers: BTreeMap<PathBuf, Vec<(u64, String, PathBuf)>>,
    /// Verified pack → its length and the files it lists.
    packs: BTreeMap<PathBuf, (u64, BTreeSet<Key>)>,
}

/// Whether the entry `file` of the pack `pack` is of the pack's own folder:
/// the only files a pack covers (a device packs its own files; a pack that
/// covered another folder's could take that device's last `seq` away, §5).
fn own_entry(pack: &Path, file: &str) -> Option<PathBuf> {
    crate::remote::safe_rel(file).filter(|f| f.parent() == pack.parent())
}

/// The files the pack `rel` covers: its entries of its own folder.
fn keys(rel: &Path, m: &Manifest) -> BTreeSet<Key> {
    m.files
        .iter()
        .filter(|(r, ..)| own_entry(rel, r).is_some())
        .map(|(r, l, h, _)| (r.clone(), *l, h.clone()))
        .collect()
}

impl Coverage {
    /// Add a pack from the bytes of one of its copies: only a verified pack
    /// covers anything. Returns whether it was verified.
    pub fn add(&mut self, rel: &Path, bytes: &[u8]) -> bool {
        let Some(m) = verify(bytes) else { return false };
        self.add_verified(rel, bytes.len() as u64, &m);
        true
    }

    /// Add the pack `rel`, `len` bytes long, whose manifest `m` was verified.
    pub fn add_verified(&mut self, rel: &Path, len: u64, m: &Manifest) {
        self.packs.insert(rel.to_path_buf(), (len, keys(rel, m)));
        for (f, len, hash, _) in &m.files {
            if let Some(f) = own_entry(rel, f) {
                self.covers
                    .entry(f)
                    .or_default()
                    .push((*len, hash.clone(), rel.to_path_buf()));
            }
        }
    }

    /// The verified packs of a folder (each checked once: [`check_file`]).
    pub fn of_folder(root: &Path) -> Self {
        let mut c = Self::default();
        for (rel, len) in files::files(root, None) {
            if is_pack(&rel)
                && let Ok(Check::Verified(m)) = check_file(&root.join(&rel))
            {
                c.add_verified(&rel, len, &m);
            }
        }
        c
    }

    pub fn is_empty(&self) -> bool {
        self.covers.is_empty()
    }

    /// The verified packs of the folder of `rel` that hold every file of a
    /// pack listing `listed` (other than `rel` itself): larger, or as large
    /// with a greater name — so two packs never supersede each other. A pack
    /// covering nothing is superseded by none.
    fn superseding(&self, rel: &Path, listed: &BTreeSet<Key>) -> Vec<&PathBuf> {
        if listed.is_empty() {
            return Vec::new();
        }
        self.packs
            .iter()
            .filter(|(p, (_, k))| {
                p.as_path() != rel
                    && p.parent() == rel.parent()
                    && listed.is_subset(k)
                    && (k.len() > listed.len() || p.as_path() > rel)
            })
            .map(|(p, _)| p)
            .collect()
    }

    /// A verified pack carries `rel` of this length: not worth copying.
    pub fn listed(&self, rel: &Path, len: u64) -> bool {
        if is_pack(rel) {
            return self
                .packs
                .get(rel)
                .is_some_and(|(n, k)| *n == len && !self.superseding(rel, k).is_empty());
        }
        self.covers
            .get(rel)
            .is_some_and(|v| v.iter().any(|(l, _, _)| *l == len))
    }

    /// The verified packs listing `rel` with this length, whatever its bytes
    /// (for a pack: its superseding packs, when `rel` is one of them).
    pub fn listing(&self, rel: &Path, len: u64) -> Vec<&PathBuf> {
        if is_pack(rel) {
            return match self.packs.get(rel) {
                Some((n, k)) if *n == len => self.superseding(rel, k),
                _ => Vec::new(),
            };
        }
        self.covers
            .get(rel)
            .map(|v| {
                v.iter()
                    .filter(|(l, _, _)| *l == len)
                    .map(|(_, _, p)| p)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The packs holding exactly `bytes` as `rel` (for a pack: every file
    /// its verified `bytes` list).
    pub fn holding<'a>(&'a self, rel: &Path, bytes: &[u8]) -> Vec<&'a PathBuf> {
        if is_pack(rel) {
            return match verify(bytes) {
                Some(m) => self.superseding(rel, &keys(rel, &m)),
                None => Vec::new(),
            };
        }
        let Some(v) = self.covers.get(rel) else {
            return Vec::new();
        };
        let hash = hash64(bytes);
        v.iter()
            .filter(|(len, h, _)| *len == bytes.len() as u64 && *h == hash)
            .map(|(_, _, p)| p)
            .collect()
    }
}

/// Every `journal/<device>/` file of one device, relative.
pub(crate) fn own_files(root: &Path, device: &str) -> BTreeMap<PathBuf, u64> {
    files::files(root, Some(&Path::new(JOURNAL_DIR).join(device)))
}
