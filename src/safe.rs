//! The device's safe (spec §20): what keeps a bad sync — a wrong folder, a
//! damaged pack, a bug — from losing anything, and tells what each sync did.
//!
//! - **The attic** (`<dir>/attic/<rel>`): every journal file a sync removes
//!   (a file a verified pack covers, §18) is first copied here, whole and
//!   checked, on this side or from the shared side. Nothing is ever taken out
//!   of the attic; [`Safe::restore`] puts its files back into a data folder
//!   (where they are missing), whenever needed.
//! - **The trace** (`<dir>/sync-trace.jsonl`): one JSON line per file a sync
//!   copied, kept twice, removed or could not handle, and per pack written —
//!   when, through what (`folder`, `cloud`, `pack`…), which file, its length
//!   and hash. Past 2 MiB it is renamed with its date and a new one starts;
//!   none is ever deleted.
//!
//! Both live in the device's local folder, never in the shared one.

use crate::error::{Error, Result};
use crate::files::{self, hash64, rel_text};
use crate::mirror::Report;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The trace starts a new file past this size (the old one is kept).
const TRACE_MAX: u64 = 2 * 1024 * 1024;
const TRACE: &str = "sync-trace.jsonl";

/// One line of the trace.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Trace {
    pub ts: DateTime<Utc>,
    /// What did it: `folder`, `cloud`, `pack`, `restore`…
    pub via: String,
    /// `pulled`, `pushed`, `kept` (two contents, both kept), `removed`,
    /// `removed_there`, `packed`, `covered` (a file a new pack holds),
    /// `unverified` (a pack that does not hold what it lists: nothing
    /// removed on its word), `error`.
    pub action: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub len: Option<u64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hash: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

impl Trace {
    pub fn new(via: &str, action: &str, file: &str) -> Self {
        Self {
            ts: Utc::now(),
            via: via.into(),
            action: action.into(),
            file: file.into(),
            len: None,
            hash: String::new(),
            note: String::new(),
        }
    }

    /// With the length and hash of the bytes concerned.
    pub fn bytes(mut self, bytes: &[u8]) -> Self {
        self.len = Some(bytes.len() as u64);
        self.hash = hash64(bytes);
        self
    }

    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.note = note.into();
        self
    }
}

/// A device's attic and trace, in its local folder.
#[derive(Clone, Debug)]
pub struct Safe {
    dir: PathBuf,
}

impl Safe {
    /// The safe of the local folder `dir` (`<dir>/attic`, `<dir>/sync-trace.jsonl`).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn attic(&self) -> PathBuf {
        self.dir.join("attic")
    }

    /// Keep `bytes` as `rel` in the attic before a removal: written whole and
    /// read back; another content already there under that name is kept
    /// beside it (`~hash`). Only once this succeeded may the file go.
    pub fn keep(&self, rel: &Path, bytes: &[u8]) -> Result<()> {
        let mut path = self.attic().join(rel);
        if let Ok(have) = fs::read(&path) {
            if have == bytes {
                return Ok(());
            }
            path = files::beside(&path, bytes);
            if fs::read(&path).is_ok_and(|h| h == bytes) {
                return Ok(());
            }
        }
        let err = |e: String| Error::Other(format!("{}: {e}", path.display()));
        files::write_atomic(&path, bytes).map_err(|e| err(e.to_string()))?;
        match fs::read(&path) {
            Ok(back) if back == bytes => Ok(()),
            _ => Err(err("not kept as written".into())),
        }
    }

    /// The files of the attic: relative path → length.
    pub fn kept(&self) -> BTreeMap<PathBuf, u64> {
        files::files(&self.attic(), None)
    }

    /// Put the attic's files back into the data folder `data` where it lacks
    /// them (whole files; nothing replaced). Returns those put back. Harmless:
    /// the journal reads each event once, and the next sync files the covered
    /// ones away again.
    pub fn restore(&self, data: &Path) -> Result<Vec<PathBuf>> {
        let mut back = Vec::new();
        for rel in self.kept().into_keys() {
            let to = data.join(&rel);
            if to.exists() {
                continue;
            }
            let bytes = files::read(&self.attic().join(&rel))?;
            files::write_atomic(&to, &bytes)
                .map_err(|e| Error::Other(format!("{}: {e}", to.display())))?;
            self.trace(&[Trace::new("restore", "pulled", &rel_text(&rel)).bytes(&bytes)]);
            back.push(rel);
        }
        Ok(back)
    }

    fn trace_file(&self) -> PathBuf {
        self.dir.join(TRACE)
    }

    /// Append lines to the trace (never fails a sync: a trace that cannot be
    /// written is skipped).
    pub fn trace(&self, lines: &[Trace]) {
        if lines.is_empty() {
            return;
        }
        let file = self.trace_file();
        if fs::metadata(&file).is_ok_and(|m| m.len() > TRACE_MAX) {
            let old = self.dir.join(format!(
                "sync-trace-{}.jsonl",
                Utc::now().format("%Y%m%dT%H%M%S%3fZ")
            ));
            let _ = fs::rename(&file, old);
        }
        let mut buf = String::new();
        for l in lines {
            if let Ok(s) = serde_json::to_string(l) {
                buf.push_str(&s);
                buf.push('\n');
            }
        }
        let _ = fs::create_dir_all(&self.dir);
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&file) {
            let _ = f.write_all(buf.as_bytes());
        }
    }

    /// Trace what a sync did through `via` (its kept copies and removals
    /// already traced with their hashes).
    pub fn trace_report(&self, via: &str, report: &Report) {
        let line = |action: &str, p: &PathBuf| Trace::new(via, action, &rel_text(p));
        let lines: Vec<Trace> = report
            .pulled
            .iter()
            .map(|p| line("pulled", p))
            .chain(report.pushed.iter().map(|p| line("pushed", p)))
            .chain(report.diverged.iter().map(|p| line("kept", p)))
            .collect();
        self.trace(&lines);
    }

    /// The trace, oldest first: the older files (by date) then the current one.
    pub fn read_trace(&self) -> Vec<Trace> {
        let mut names: Vec<PathBuf> = fs::read_dir(&self.dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .map(|n| n.to_string_lossy())
                            .is_some_and(|n| n.starts_with("sync-trace-") && n.ends_with(".jsonl"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names.push(self.trace_file());
        names
            .iter()
            .filter_map(|p| fs::read_to_string(p).ok())
            .flat_map(|s| {
                s.lines()
                    .filter_map(|l| serde_json::from_str::<Trace>(l).ok())
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}
