//! A local cache of the journal's bytes (spec §19): one file of the device
//! (never shared) holding the content of every journal file already read,
//! so that a load reads one file plus the new ones instead of opening every
//! journal file — what made loading grow with every write.
//!
//! Format: an `.xz` file (each write adds a stream) of a first line
//! `yrust-sync-files cache 1`, then one record per file,
//! `F <length> <path>\n<bytes>\n`. A file is taken from the cache when
//! its path and length are the same as on disk (journal files never change,
//! they may only be completed); otherwise it is read and the cache updated —
//! by appending, or rewritten whole when it holds files gone or changed. A
//! cache that cannot be read is ignored and rewritten: it is only ever a
//! copy. Writers take `<cache>.lock` without waiting: a busy cache is left
//! for the next load.

use crate::files;
use crate::head;
use crate::lock::DirLock;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

const HEADER: &[u8] = b"yrust-sync-files cache 1\n";

/// The journal files under `root` (as [`files::files`] lists them) with
/// their bytes, in path order; through the cache file `cache` when given.
/// A file that cannot be read is left out (and not cached).
pub fn read_files(root: &Path, cache: Option<&Path>) -> Vec<(PathBuf, Vec<u8>)> {
    let listed = files::files(root, None);
    let Some(cache) = cache else {
        return listed
            .into_keys()
            .filter_map(|rel| Some((rel.clone(), fs::read(root.join(&rel)).ok()?)))
            .collect();
    };
    let raw = fs::read(cache).unwrap_or_default();
    let (text, whole) = head::expand(&raw);
    let (mut cached, parsed) = parse(&text);
    let intact = parsed && (whole || raw.is_empty());
    let mut out = Vec::with_capacity(listed.len());
    let mut new = Vec::new();
    let mut stale = !intact;
    for (rel, len) in listed {
        match cached.remove(&rel) {
            Some(b) if b.len() as u64 == len => out.push((rel, b)),
            other => {
                stale |= other.is_some();
                if let Ok(b) = fs::read(root.join(&rel)) {
                    new.push(out.len());
                    out.push((rel, b));
                }
            }
        }
    }
    stale |= !cached.is_empty();
    if stale || !new.is_empty() {
        let dir = cache.parent().unwrap_or(Path::new("."));
        let name = format!(
            "{}.lock",
            cache
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default()
        );
        if let Ok(Some(_lock)) = DirLock::try_exclusive(dir, &name) {
            let _ = if stale {
                let mut all = HEADER.to_vec();
                for (rel, b) in &out {
                    record(&mut all, rel, b);
                }
                head::compress(&all, 0)
                    .map_err(std::io::Error::other)
                    .and_then(|z| files::write_atomic(cache, &z))
            } else {
                append(cache, new.iter().map(|i| &out[*i]))
            };
        }
    }
    out
}

fn record(buf: &mut Vec<u8>, rel: &Path, bytes: &[u8]) {
    buf.extend_from_slice(format!("F {} {}\n", bytes.len(), files::rel_text(rel)).as_bytes());
    buf.extend_from_slice(bytes);
    buf.push(b'\n');
}

fn append<'a>(
    cache: &Path,
    records: impl Iterator<Item = &'a (PathBuf, Vec<u8>)>,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    if fs::metadata(cache).map(|m| m.len()).unwrap_or(0) == 0 {
        buf.extend_from_slice(HEADER);
    }
    for (rel, b) in records {
        record(&mut buf, rel, b);
    }
    if let Some(dir) = cache.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(cache)?;
    f.write_all(&head::compress(&buf, 0).map_err(std::io::Error::other)?)
}

/// The records of a cache file (the last one of a path wins), and whether
/// the whole file was understood (a torn last record is not).
fn parse(bytes: &[u8]) -> (BTreeMap<PathBuf, Vec<u8>>, bool) {
    let mut out = BTreeMap::new();
    if bytes.is_empty() {
        return (out, true);
    }
    let Some(mut rest) = bytes.strip_prefix(HEADER) else {
        return (out, false);
    };
    while !rest.is_empty() {
        let Some(end) = rest.iter().position(|b| *b == b'\n') else {
            return (out, false);
        };
        let line = String::from_utf8_lossy(&rest[..end]);
        let Some((len, rel)) = line.strip_prefix("F ").and_then(|l| l.split_once(' ')) else {
            return (out, false);
        };
        let (Ok(len), Some(rel)) = (len.parse::<usize>(), crate::remote::safe_rel(rel)) else {
            return (out, false);
        };
        let body = &rest[end + 1..];
        if body.len() < len + 1 || body[len] != b'\n' {
            return (out, false);
        }
        out.insert(rel, body[..len].to_vec());
        rest = &body[len + 1..];
    }
    (out, true)
}
