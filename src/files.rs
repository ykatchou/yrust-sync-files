//! The file primitives of the spec (`docs/sync-spec.md` §3, §6, §8): journal
//! files of a root, crash-safe whole-file writes, the kept-copy name.

use crate::error::{Error, Result};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// The journal's folder under a root (the data folder, the shared folder).
pub const JOURNAL_DIR: &str = "journal";

/// A shorter copy in the shared folder changed this recently may still be
/// being written by the sync app: left alone until the next sync (§6).
pub const FRESH: Duration = Duration::from_secs(30);

/// Every file under `<root>/journal` whose name `keep` takes, sorted.
fn walk(root: &Path, keep: fn(&str) -> bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.join(JOURNAL_DIR)];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if keep(&e.file_name().to_string_lossy()) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// Every `*.jsonl` under `<root>/journal`, sorted (hidden ones included:
/// a reader may want them; `files` leaves them out).
pub fn journal_files(root: &Path) -> Vec<PathBuf> {
    walk(root, |n| n.ends_with(".jsonl") && n != ".jsonl")
}

/// Journal files under `root` (`journal/**/*.jsonl`, hidden and empty ones
/// aside; only those under `only` when given): relative path → length.
pub fn files(root: &Path, only: Option<&Path>) -> BTreeMap<PathBuf, u64> {
    let mut found = journal_files(root);
    found.retain(|p| only.is_none_or(|o| p.starts_with(root.join(o))));
    lengths(root, found)
}

/// The journal files of a shared folder: as [`files`], and the compressed
/// heads (`*.jsonl.xz`, §21).
pub fn shared_files(root: &Path) -> BTreeMap<PathBuf, u64> {
    let keep = |n: &str| n.ends_with(".jsonl") || n.ends_with(".jsonl.xz");
    lengths(root, walk(root, keep))
}

fn lengths(root: &Path, found: Vec<PathBuf>) -> BTreeMap<PathBuf, u64> {
    found
        .into_iter()
        .filter(|p| {
            !p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with('.'))
        })
        .filter_map(|p| {
            let len = fs::metadata(&p).ok()?.len();
            let rel = p.strip_prefix(root).ok()?.to_path_buf();
            (len > 0).then_some((rel, len))
        })
        .collect()
}

pub fn read(p: &Path) -> Result<Vec<u8>> {
    fs::read(p).map_err(|e| Error::Other(format!("{}: {e}", p.display())))
}

/// Write a whole file under `root` (`write_atomic_in`). Its folders are made
/// one by one below `root`, which must exist: a root that vanished during
/// the sync (a drive unmounted) is never recreated (§8).
pub fn write(root: &Path, p: &Path, bytes: &[u8]) -> Result<()> {
    let missing = || Error::Missing(root.display().to_string());
    if !root.is_dir() {
        return Err(missing());
    }
    let rel = p
        .parent()
        .and_then(|d| d.strip_prefix(root).ok())
        .ok_or_else(|| Error::Other(format!("{}: outside {}", p.display(), root.display())))?;
    let mut dir = root.to_path_buf();
    for part in rel.components() {
        dir.push(part);
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(missing()),
            Err(e) => return Err(Error::Other(format!("{}: {e}", dir.display()))),
        }
    }
    write_atomic_in(p, bytes).map_err(|e| Error::Other(format!("{}: {e}", p.display())))
}

/// The device's own data folder, made when missing (a new device that has
/// written nothing yet) — unlike the shared folder, never made by a sync.
pub fn own_root(data: &Path) -> Result<()> {
    fs::create_dir_all(data).map_err(|e| Error::Other(format!("{}: {e}", data.display())))
}

/// Atomically replace `path` with `bytes`, its folders created (local
/// state: a status, a settings file — never the shared folder).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    write_atomic_in(path, bytes)
}

/// Atomically replace `path` with `bytes`, in a folder that must exist
/// (never created here): a temporary name unique to this write, fsync, the
/// length written checked, then the rename (§8).
pub fn write_atomic_in(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "data".into());
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    // Unique per write: two threads (or processes) may write the same file at once.
    let tmp = dir.join(format!(
        ".{name}.{}-{nanos:x}-{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    // The length is checked on the temporary file, before it takes the name:
    // after the rename, another writer of the same name may already have
    // replaced it (two processes, a sync app).
    let written = (|| {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        let len = f.metadata()?.len();
        if len != bytes.len() as u64 {
            return Err(std::io::Error::other(format!(
                "{}: {len} bytes written of {}",
                path.display(),
                bytes.len()
            )));
        }
        fs::rename(&tmp, path)
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Changed less than `FRESH` ago.
pub fn fresh(p: &Path) -> bool {
    fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < FRESH)
}

/// The name kept for another content of `p`: `<stem>~<hash>.jsonl` (§6).
pub fn beside(p: &Path, content: &[u8]) -> PathBuf {
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    p.with_file_name(format!("{stem}~{}.jsonl", short_hash(content)))
}

/// FNV-1a 64, low 32 bits in hex: every implementation (any language) names a
/// kept copy alike. `short_hash(b"a") == "8601ec8c"`.
pub fn short_hash(bytes: &[u8]) -> String {
    format!("{:08x}", fnv64(bytes) & 0xffff_ffff)
}

/// FNV-1a 64 in hex (16 chars): what a pack's manifest records of each file
/// it covers. `hash64(b"a") == "af63dc4c8601ec8c"`.
pub fn hash64(bytes: &[u8]) -> String {
    format!("{:016x}", fnv64(bytes))
}

/// FNV-1a 64.
pub fn fnv64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// A relative path as `/`-separated text (`journal/<device>/<file>`).
pub fn rel_text(p: &Path) -> String {
    p.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}
