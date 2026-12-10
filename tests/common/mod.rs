//! Test helpers: temporary folders, journal files as an app writes them, an
//! in-memory shared store and an in-memory cloud, both with faults to inject,
//! and a small deterministic random generator (no dependency).

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};
use sync_files::{Change, Error, Mirror, Own, Remote, RemoteFile, Shared};

/// A fresh, empty folder of its own.
pub fn tmp(tag: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("sync_files_{tag}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// The attic and trace of the device whose data folder is `data` (beside it).
pub fn safe_of(data: &Path) -> sync_files::Safe {
    sync_files::Safe::new(data.with_extension("local"))
}

/// A shared folder that exists.
pub fn drive(root: &Path) -> PathBuf {
    let d = root.join("drive");
    fs::create_dir_all(&d).unwrap();
    d
}

/// A device: its data folder (made) and its mirror of `drive`, the status
/// and locks in the data folder, its own folder `journal/<name>`.
pub fn device(root: &Path, name: &str, drive: &Path) -> (PathBuf, Mirror) {
    let data = root.join(name);
    fs::create_dir_all(&data).unwrap();
    let m = Mirror::new(drive, &data).own(Own::new(name, &data, "journal.lock"));
    (data, m)
}

/// `journal/<device>/<time>-<seq>.jsonl`, the name an app gives a write.
pub fn rel_of(device: &str, seq: u32) -> PathBuf {
    PathBuf::from(format!(
        "journal/{device}/20261204T{:09}Z-{seq:06}.jsonl",
        120_000_000 + seq
    ))
}

/// A journal file written by `device` as the app's own writer does: whole,
/// atomically (a sync running meanwhile never sees half of it).
pub fn write_event(data: &Path, device: &str, seq: u32, body: &str) -> PathBuf {
    let rel = rel_of(device, seq);
    sync_files::write_atomic(&data.join(&rel), format!("{body}\n").as_bytes()).unwrap();
    rel
}

/// Any file under a root, its folders made.
pub fn put(root: &Path, rel: &Path, bytes: &[u8]) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, bytes).unwrap();
}

/// Make a file look old (not "being written").
pub fn age(p: &Path) {
    let old = SystemTime::now() - Duration::from_secs(600);
    fs::File::options()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(old)
        .unwrap();
}

/// The journal files of a root, by relative path.
pub fn names(root: &Path) -> Vec<PathBuf> {
    sync_files::files::files(root, None).into_keys().collect()
}

/// The journal files of a root with their contents.
pub fn contents(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    sync_files::files::files(root, None)
        .into_keys()
        .map(|rel| (rel.clone(), fs::read(root.join(&rel)).unwrap()))
        .collect()
}

/// Every file under a root (any name), relative: to see stray temp files.
pub fn all_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p.strip_prefix(root).unwrap().to_path_buf());
            }
        }
    }
    out.sort();
    out
}

/// A tiny deterministic generator (xorshift): reproducible scenarios.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    pub fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

/// Faults a [`Mem`] store or a [`FakeCloud`] can be told to have.
#[derive(Default)]
pub struct Faults {
    pub unreachable: bool,
    /// Every operation fails.
    pub offline: bool,
    /// The next writes fail (count).
    pub fail_writes: usize,
    /// The next writes keep only half of the bytes, then fail (a copy cut short).
    pub cut_writes: usize,
    /// Reported as being written (`fresh`).
    pub fresh: bool,
}

/// A shared store without paths (as Android's document trees), with faults.
#[derive(Default)]
pub struct Mem {
    pub files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    pub faults: Mutex<Faults>,
    pub writes: AtomicUsize,
    pub reads: AtomicUsize,
}

impl Mem {
    pub fn get(&self, rel: &Path) -> Option<Vec<u8>> {
        self.files.lock().unwrap().get(rel).cloned()
    }
    pub fn set(&self, rel: &Path, bytes: &[u8]) {
        self.files
            .lock()
            .unwrap()
            .insert(rel.to_path_buf(), bytes.to_vec());
    }
    pub fn names(&self) -> Vec<PathBuf> {
        self.files.lock().unwrap().keys().cloned().collect()
    }
    pub fn faults(&self) -> std::sync::MutexGuard<'_, Faults> {
        self.faults.lock().unwrap()
    }
}

impl Shared for Mem {
    fn describe(&self) -> String {
        "mem://drive/app".into()
    }
    fn reachable(&self) -> sync_files::Result<()> {
        if self.faults().unreachable {
            Err(Error::Missing(self.describe()))
        } else {
            Ok(())
        }
    }
    fn files(&self) -> sync_files::Result<BTreeMap<PathBuf, u64>> {
        if self.faults().offline {
            return Err("offline".into());
        }
        Ok(self
            .files
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| (k.clone(), v.len() as u64))
            .collect())
    }
    fn read(&self, rel: &Path) -> sync_files::Result<Vec<u8>> {
        if self.faults().offline {
            return Err("offline".into());
        }
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.get(rel)
            .ok_or_else(|| format!("{}: missing", rel.display()).into())
    }
    fn write(&self, rel: &Path, bytes: &[u8]) -> sync_files::Result<()> {
        let mut f = self.faults();
        if f.offline {
            return Err("offline".into());
        }
        if f.fail_writes > 0 {
            f.fail_writes -= 1;
            return Err("write refused".into());
        }
        if f.cut_writes > 0 {
            f.cut_writes -= 1;
            drop(f);
            self.set(rel, &bytes[..bytes.len() / 2]);
            return Err("write cut short".into());
        }
        drop(f);
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.set(rel, bytes);
        Ok(())
    }
    fn exists(&self, rel: &Path) -> bool {
        self.files.lock().unwrap().contains_key(rel)
    }
    fn fresh(&self, _: &Path) -> bool {
        self.faults().fresh
    }
    fn can_remove(&self) -> bool {
        true
    }
    fn remove(&self, rel: &Path) -> sync_files::Result<()> {
        if self.faults().offline {
            return Err("offline".into());
        }
        self.files.lock().unwrap().remove(rel);
        Ok(())
    }
}

/// An in-memory cloud: an append-only list of files, with faults.
#[derive(Default)]
pub struct FakeCloud {
    pub files: Vec<(RemoteFile, Vec<u8>)>,
    /// Ids removed (trashed by a person): reported as `Gone`.
    pub gone: Vec<String>,
    pub reads: usize,
    pub listings: usize,
    pub faults: Faults,
    /// `changes` fails (a token expired): a whole listing instead.
    pub changes_fail: bool,
    /// Reported size off by one on upload.
    pub short_upload: bool,
    /// Files can be deleted (§18).
    pub deletable: bool,
}

impl FakeCloud {
    pub fn rels(&self) -> std::collections::BTreeSet<String> {
        self.files
            .iter()
            .filter(|(f, _)| !self.gone.contains(&f.id))
            .map(|(f, _)| f.rel.clone())
            .collect()
    }
    pub fn remove(&mut self, rel: &str) {
        let ids: Vec<String> = self
            .files
            .iter()
            .filter(|(f, _)| f.rel == rel)
            .map(|(f, _)| f.id.clone())
            .collect();
        self.gone.extend(ids);
    }
}

impl Remote for FakeCloud {
    fn can_delete(&self) -> bool {
        self.deletable
    }
    fn delete(&mut self, id: &str) -> sync_files::Result<()> {
        if self.faults.offline {
            return Err("offline".into());
        }
        self.gone.push(id.to_string());
        Ok(())
    }
    fn start_token(&mut self) -> sync_files::Result<String> {
        if self.faults.offline {
            return Err("offline".into());
        }
        Ok(format!("{}:{}", self.files.len(), self.gone.len()))
    }
    fn list_all(&mut self) -> sync_files::Result<Vec<RemoteFile>> {
        if self.faults.offline {
            return Err("offline".into());
        }
        self.listings += 1;
        Ok(self
            .files
            .iter()
            .filter(|(f, _)| !self.gone.contains(&f.id))
            .map(|(f, _)| f.clone())
            .collect())
    }
    fn changes(&mut self, token: &str) -> sync_files::Result<(Vec<Change>, String)> {
        if self.faults.offline || self.changes_fail {
            return Err("offline".into());
        }
        let (files, gone) = token.split_once(':').ok_or("bad token")?;
        let (files, gone): (usize, usize) = (
            files.parse().map_err(|_| "bad token")?,
            gone.parse().map_err(|_| "bad token")?,
        );
        let mut out: Vec<Change> = self.files[files.min(self.files.len())..]
            .iter()
            .map(|(f, _)| Change::File(f.clone()))
            .collect();
        out.extend(
            self.gone[gone.min(self.gone.len())..]
                .iter()
                .map(|id| Change::Gone(id.clone())),
        );
        Ok((out, format!("{}:{}", self.files.len(), self.gone.len())))
    }
    fn read(&mut self, id: &str) -> sync_files::Result<Vec<u8>> {
        if self.faults.offline {
            return Err("offline".into());
        }
        self.reads += 1;
        self.files
            .iter()
            .find(|(f, _)| f.id == id)
            .map(|(_, b)| b.clone())
            .ok_or_else(|| "no such file".into())
    }
    fn create(&mut self, rel: &str, bytes: &[u8]) -> sync_files::Result<RemoteFile> {
        if self.faults.offline {
            return Err("offline".into());
        }
        if self.faults.fail_writes > 0 {
            self.faults.fail_writes -= 1;
            return Err("upload refused".into());
        }
        let size = bytes.len() as u64 - u64::from(self.short_upload);
        let f = RemoteFile {
            id: format!("id{}", self.files.len()),
            rel: rel.into(),
            size,
        };
        self.files.push((f.clone(), bytes.to_vec()));
        Ok(f)
    }
}
