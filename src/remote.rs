//! Transport through a cloud API (§17): the journal replicated in a store
//! whose files have ids and are uploaded whole (Google Drive's
//! `appDataFolder`…), so that a device needs no sync app nor folder.
//!
//! - remote files are only ever **created**, never updated; a remote file
//!   (an id) is immutable, so each one is examined once (`settled`); the
//!   only deletion is of a file a pack verified on both sides holds byte for
//!   byte (§18), read and kept in the attic first (§20), and only with a
//!   provider that can delete ([`Remote::can_delete`]);
//! - a remote file this device lacks is downloaded; a local file whose name
//!   is missing remotely is uploaded — of every device;
//! - same name, different content: a remote copy that extends ours replaces
//!   ours; otherwise both are kept, on both sides (`<name>~<hash>.jsonl`);
//! - the remote list is kept between syncs ([`RemoteList`], in the app's
//!   state file) and updated incrementally, with a whole listing once a day;
//! - a file that fails is skipped, the others still travel, and the sync
//!   ends as failed: the next one tries it again;
//! - every copy, kept copy and removal is traced in the device's [`Safe`].
//!
//! The provider itself (HTTP, sign-in) is the app's: a [`Remote`].

use crate::error::{Error, Fails, Result};
use crate::files::{self, beside, rel_text};
use crate::lock::DirLock;
use crate::mirror::{Own, Report};
use crate::pack::{self, Check, Coverage};
use crate::safe::{Safe, Trace};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

/// A whole listing at least this often (the incremental one could miss something).
const FULL_EVERY_HOURS: i64 = 24;

/// A file of the remote store.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RemoteFile {
    pub id: String,
    /// Path relative to the journal's root: `journal/<device>/<file>.jsonl`.
    pub rel: String,
    pub size: u64,
}

/// What changed remotely since a token.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    File(RemoteFile),
    Gone(String),
}

/// A cloud store: list, read, create — never update; delete only what a
/// verified pack holds, when it can.
pub trait Remote {
    /// A token marking "now" for `changes`.
    fn start_token(&mut self) -> Result<String>;
    fn list_all(&mut self) -> Result<Vec<RemoteFile>>;
    /// Changes since `token`, and the token to use next.
    fn changes(&mut self, token: &str) -> Result<(Vec<Change>, String)>;
    fn read(&mut self, id: &str) -> Result<Vec<u8>>;
    /// Upload a new file (never replaces one).
    fn create(&mut self, rel: &str, bytes: &[u8]) -> Result<RemoteFile>;
    /// Whether [`Remote::delete`] works (default: no; covered files then stay).
    fn can_delete(&self) -> bool {
        false
    }
    /// Delete a remote file — only ever one a verified pack holds (§18).
    fn delete(&mut self, id: &str) -> Result<()> {
        Err(Error::Other(format!("{id}: cannot delete")))
    }
}

/// The remote list kept between syncs. Flatten it into the app's state file
/// (`#[serde(flatten)]`): its keys are `token`, `full_at`, `files`, `settled`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct RemoteList {
    pub token: Option<String>,
    pub full_at: Option<DateTime<Utc>>,
    /// Remote files known: id → (rel, size).
    pub files: BTreeMap<String, (String, u64)>,
    /// Remote ids already compared with the local copy.
    pub settled: BTreeSet<String>,
    /// Remote packs read and found to hold what they list (§18).
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub verified: BTreeSet<String>,
}

impl RemoteList {
    /// Bring the list up to date: the changes since the token, else (or
    /// once a day) a whole listing.
    pub fn refresh(&mut self, remote: &mut dyn Remote) -> Result<()> {
        let stale = self
            .full_at
            .is_none_or(|t| Utc::now() - t > Duration::hours(FULL_EVERY_HOURS));
        if let (Some(token), false) = (self.token.clone(), stale)
            && let Ok((changes, next)) = remote.changes(&token)
        {
            for c in changes {
                match c {
                    Change::File(f) => {
                        self.files.insert(f.id, (f.rel, f.size));
                    }
                    Change::Gone(id) => {
                        self.files.remove(&id);
                        self.settled.remove(&id);
                        self.verified.remove(&id);
                    }
                }
            }
            self.token = Some(next);
            return Ok(());
        }
        // The token first: a change made during the listing shows next time.
        let token = remote.start_token()?;
        self.files = remote
            .list_all()?
            .into_iter()
            .map(|f| (f.id, (f.rel, f.size)))
            .collect();
        self.settled.retain(|id| self.files.contains_key(id));
        self.verified.retain(|id| self.files.contains_key(id));
        self.token = Some(token);
        self.full_at = Some(Utc::now());
        Ok(())
    }
}

/// A remote path accepted here: `journal/…/<name>.jsonl`, plain `/`-separated
/// parts only (no empty part, no `.` nor `..`), no hidden file.
pub fn safe_rel(rel: &str) -> Option<PathBuf> {
    let parts: Vec<&str> = rel.split('/').collect();
    let p = PathBuf::from(rel);
    let ok = parts.len() >= 2
        && parts[0] == files::JOURNAL_DIR
        && rel.ends_with(".jsonl")
        && parts
            .iter()
            .all(|s| !s.is_empty() && *s != "." && *s != "..")
        && !parts.last()?.starts_with('.')
        && p.components().all(|c| matches!(c, Component::Normal(_)));
    ok.then_some(p)
}

/// Copy what each side lacks to the other. `data`: the journal's root here;
/// `own`: this device's folder and journal lock (files brought into it);
/// `safe`: the device's attic and trace. A file that fails is skipped and
/// the others still travel; the sync then ends as failed (§6).
pub fn sync_remote(
    data: &Path,
    own: Option<&Own>,
    remote: &mut dyn Remote,
    list: &mut RemoteList,
    push: bool,
    safe: &Safe,
) -> Result<Report> {
    let mut report = Report::default();
    let done = Run {
        data,
        own,
        remote,
        list,
        push,
        safe,
        report: &mut report,
        here: BTreeMap::new(),
        fails: Fails::default(),
        bad: BTreeSet::new(),
        local: BTreeMap::new(),
    }
    .copy();
    // What was copied is traced even when the sync then failed.
    safe.trace_report("cloud", &report);
    done.map(|()| report)
}

/// One sync through a cloud API: what it works on.
struct Run<'a> {
    data: &'a Path,
    own: Option<&'a Own>,
    remote: &'a mut dyn Remote,
    list: &'a mut RemoteList,
    push: bool,
    safe: &'a Safe,
    report: &'a mut Report,
    /// The journal files here: relative path → length.
    here: BTreeMap<PathBuf, u64>,
    /// The files that failed: skipped, the sync going on (§6).
    fails: Fails,
    /// Remote packs read in this sync and found not verified: not read again.
    bad: BTreeSet<String>,
    /// Packs read here in this sync for a removal: their length if verified.
    local: BTreeMap<PathBuf, Option<u64>>,
}

impl Run<'_> {
    /// The journal lock when `rel` is in this device's own folder.
    fn guard(&self, rel: &Path) -> Result<Option<DirLock>> {
        match self.own {
            Some(o) => o.guard(rel),
            None => Ok(None),
        }
    }

    /// The algorithm of §17.
    fn copy(mut self) -> Result<()> {
        self.list.refresh(self.remote)?;
        files::own_root(self.data)?;
        self.here = files::files(self.data, None);
        // A head grows (§21); a remote file never does: the small files travel.
        self.here.retain(|r, _| !crate::head::is_head(r));
        // Remote files, grouped by name (two devices may upload the same name).
        let mut by_rel: BTreeMap<String, Vec<(String, u64)>> = BTreeMap::new();
        for (id, (rel, size)) in &self.list.files {
            by_rel
                .entry(rel.clone())
                .or_default()
                .push((id.clone(), *size));
        }
        // Packs first: the files they cover need not travel (§18).
        let mut ordered: Vec<(&String, &Vec<(String, u64)>)> = by_rel.iter().collect();
        ordered.sort_by_key(|(r, _)| !pack::is_pack(Path::new(r.as_str())));
        let mut cover: Option<Coverage> = None;
        for (rel_s, variants) in ordered {
            let Some(rel) = safe_rel(rel_s).filter(|r| !crate::head::is_head(r)) else {
                continue;
            };
            let is_pack = pack::is_pack(&rel);
            if !is_pack && cover.is_none() {
                // Every remote pack is here by now (or failed).
                cover = Some(Coverage::of_folder(self.data));
            }
            for (id, size) in variants {
                if *size == 0 {
                    continue;
                }
                // Nothing to do: a pack carries it, it is as long as ours,
                // or this id was compared with ours already.
                let known = (!is_pack && cover.as_ref().is_some_and(|c| c.listed(&rel, *size)))
                    || self
                        .here
                        .get(&rel)
                        .is_some_and(|n| n == size || self.list.settled.contains(id));
                if !known {
                    let done = self.take(&rel, id, *size);
                    if self.fails.file(&rel, done)?.is_none() {
                        continue; // not settled: the next sync reads it again
                    }
                }
                self.list.settled.insert(id.clone());
            }
        }
        let cover = cover.unwrap_or_else(|| Coverage::of_folder(self.data));
        if self.push {
            // An empty remote file (an upload that failed half-way) does not
            // count: ours goes up beside it.
            let names: BTreeSet<String> = self
                .list
                .files
                .values()
                .filter(|(_, size)| *size > 0)
                .map(|(r, _)| r.clone())
                .collect();
            let mine: Vec<PathBuf> = self
                .here
                .iter()
                .filter(|(rel, len)| !cover.listed(rel, **len))
                .map(|(rel, _)| rel.clone())
                .collect();
            for rel in mine {
                let name = rel_text(&rel);
                if names.contains(&name) {
                    continue;
                }
                let done = self.send(&rel, &name);
                self.fails.file(&rel, done)?;
            }
        }
        for rel in self.here.keys().filter(|r| pack::is_pack(r)) {
            if let Ok(Check::Damaged) = pack::check_file(&self.data.join(rel)) {
                self.report.unverified.push(rel.clone());
            }
        }
        if !cover.is_empty() {
            self.remove_covered(&cover)?;
        }
        self.fails.end()
    }

    /// One row of the table of §17: the remote file `id`, named `rel` and
    /// `size` bytes long, compared with ours.
    fn take(&mut self, rel: &Path, id: &str, size: u64) -> Result<()> {
        let path = self.data.join(rel);
        let theirs = download(self.remote, id, size, rel)?;
        if !self.here.contains_key(rel) {
            let _own = self.guard(rel)?;
            files::write(self.data, &path, &theirs)?;
            self.here.insert(rel.to_path_buf(), theirs.len() as u64);
            self.report.pulled.push(rel.to_path_buf());
            return Ok(());
        }
        let mine = files::read(&path)?;
        // A remote copy that extends ours replaces it; else ours goes up as a kept copy.
        let ours_up = if theirs.starts_with(&mine) {
            let _own = self.guard(rel)?;
            files::write(self.data, &path, &theirs)?;
            self.here.insert(rel.to_path_buf(), theirs.len() as u64);
            self.report.pulled.push(rel.to_path_buf());
            false
        } else if mine.starts_with(&theirs) {
            true
        } else {
            // Two contents under one name: both kept, on both sides.
            self.keep_beside(rel, &theirs)?;
            self.report.diverged.push(rel.to_path_buf());
            true
        };
        if self.push && ours_up {
            let up = rel_text(beside(rel, &mine).as_path());
            if !self.list.files.values().any(|(r, s)| r == &up && *s > 0) {
                // The same name here too: both sides end with the same files.
                self.keep_beside(rel, &mine)?;
                let f = upload(self.remote, &up, &mine)?;
                self.list.files.insert(f.id.clone(), (f.rel, f.size));
                self.list.settled.insert(f.id);
                self.report.pushed.push(PathBuf::from(&up));
            }
        }
        Ok(())
    }

    /// Write `bytes` here beside `rel` as a kept copy (`<stem>~<hash>.jsonl`),
    /// unless it is there already.
    fn keep_beside(&mut self, rel: &Path, bytes: &[u8]) -> Result<()> {
        let kept = beside(rel, bytes);
        let path = self.data.join(&kept);
        if !path.exists() {
            let _own = self.guard(rel)?;
            files::write(self.data, &path, bytes)?;
            self.here.insert(kept, bytes.len() as u64);
        }
        Ok(())
    }

    /// Upload our file `rel` under `name`.
    fn send(&mut self, rel: &Path, name: &str) -> Result<()> {
        let bytes = files::read(&self.data.join(rel))?;
        let f = upload(self.remote, name, &bytes)?;
        self.list.files.insert(f.id.clone(), (f.rel, f.size));
        self.list.settled.insert(f.id);
        self.report.pushed.push(rel.to_path_buf());
        Ok(())
    }

    /// Whether the remote copy `id` of a pack, listed with length `len`,
    /// holds what it lists. Read once: the state remembers the ones that do
    /// (a remote file never changes), this sync the ones that do not.
    fn verified_remote(&mut self, id: &str, len: u64) -> bool {
        if self.list.verified.contains(id) {
            return true;
        }
        if self.bad.contains(id) {
            return false;
        }
        let ok = self
            .remote
            .read(id)
            .is_ok_and(|b| b.len() as u64 == len && pack::verify(&b).is_some());
        if ok {
            self.list.verified.insert(id.to_string());
        } else {
            self.bad.insert(id.to_string());
        }
        ok
    }

    /// Whether the pack `p` is verified here — read now, once per sync,
    /// whatever was checked before: a removal depends on it — and remotely.
    fn verified_both(&mut self, p: &Path) -> bool {
        let len = match self.local.get(p) {
            Some(len) => *len,
            None => {
                let len = files::read(&self.data.join(p))
                    .ok()
                    .filter(|b| pack::verify(b).is_some())
                    .map(|b| b.len() as u64);
                self.local.insert(p.to_path_buf(), len);
                len
            }
        };
        let Some(len) = len else { return false };
        let name = rel_text(p);
        let ids: Vec<String> = self
            .list
            .files
            .iter()
            .filter(|(_, (r, s))| *r == name && *s == len)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter().any(|id| self.verified_remote(&id, len))
    }

    /// A pack holding `bytes` as `rel`, verified here and remotely.
    fn held_on_both(&mut self, cover: &Coverage, rel: &Path, bytes: &[u8]) -> Option<PathBuf> {
        let packs: Vec<PathBuf> = cover.holding(rel, bytes).into_iter().cloned().collect();
        packs.into_iter().find(|p| self.verified_both(p))
    }

    /// Remove the files a pack verified on both sides holds byte for byte —
    /// here, and remotely when the provider can delete — each kept in the
    /// attic first and traced (§18, §20).
    fn remove_covered(&mut self, cover: &Coverage) -> Result<()> {
        for (rel, len) in files::files(self.data, None) {
            if !cover.listed(&rel, len) || self.fails.failed(&rel) {
                continue;
            }
            let done = self.remove_here(cover, &rel);
            self.fails.file(&rel, done)?;
        }
        if self.push && self.remote.can_delete() {
            let candidates: Vec<(String, PathBuf, u64)> = self
                .list
                .files
                .iter()
                .filter_map(|(id, (r, s))| {
                    let rel = safe_rel(r)?;
                    cover.listed(&rel, *s).then(|| (id.clone(), rel, *s))
                })
                .collect();
            for (id, rel, size) in candidates {
                if self.fails.failed(&rel) {
                    continue;
                }
                let done = self.remove_there(cover, &id, &rel, size);
                self.fails.file(&rel, done)?;
            }
        }
        Ok(())
    }

    /// Remove our covered file `rel`, if a pack holding its bytes is
    /// verified on both sides.
    fn remove_here(&mut self, cover: &Coverage, rel: &Path) -> Result<()> {
        let bytes = files::read(&self.data.join(rel))?;
        let Some(p) = self.held_on_both(cover, rel, &bytes) else {
            return Ok(());
        };
        self.safe.keep(rel, &bytes)?;
        let _own = self.guard(rel)?;
        if std::fs::remove_file(self.data.join(rel)).is_ok() {
            self.safe
                .trace(&[Trace::new("cloud", "removed", &rel_text(rel))
                    .bytes(&bytes)
                    .note(rel_text(&p))]);
            self.report.removed.push(rel.to_path_buf());
        }
        Ok(())
    }

    /// Delete the covered remote file `id` (`rel`, `size` bytes), if a pack
    /// holding its bytes is verified on both sides.
    fn remove_there(&mut self, cover: &Coverage, id: &str, rel: &Path, size: u64) -> Result<()> {
        // Not even read unless a pack listing it is verified on both sides.
        let packs: Vec<PathBuf> = cover.listing(rel, size).into_iter().cloned().collect();
        if !packs.iter().any(|p| self.verified_both(p)) {
            return Ok(());
        }
        let bytes = download(self.remote, id, size, rel)?;
        let Some(p) = self.held_on_both(cover, rel, &bytes) else {
            return Ok(());
        };
        self.safe.keep(rel, &bytes)?;
        self.remote.delete(id)?;
        self.list.files.remove(id);
        self.list.settled.remove(id);
        self.list.verified.remove(id);
        self.safe
            .trace(&[Trace::new("cloud", "removed_there", &rel_text(rel))
                .bytes(&bytes)
                .note(rel_text(&p))]);
        self.report.removed_there.push(rel.to_path_buf());
        Ok(())
    }
}

/// Read the remote file `id`, listed as `rel` with `size` bytes, whole.
/// Bytes that are not as many as listed (a download cut short) are never
/// taken for the file: an error, the next sync reads it again.
fn download(remote: &mut dyn Remote, id: &str, size: u64, rel: &Path) -> Result<Vec<u8>> {
    let bytes = remote.read(id)?;
    if bytes.len() as u64 != size {
        return Err(Error::Other(format!(
            "download cut short: {}",
            rel_text(rel)
        )));
    }
    Ok(bytes)
}

/// Upload, then check the size the store reports.
fn upload(remote: &mut dyn Remote, rel: &str, bytes: &[u8]) -> Result<RemoteFile> {
    let f = remote.create(rel, bytes)?;
    if f.size != bytes.len() as u64 {
        return Err(Error::ShortUpload(rel.to_string()));
    }
    Ok(f)
}
