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
//! - every copy, kept copy and removal is traced in the device's [`Safe`].
//!
//! The provider itself (HTTP, sign-in) is the app's: a [`Remote`].

use crate::error::{Error, Result};
use crate::files::{self, beside, rel_text};
use crate::mirror::{Own, Report};
use crate::pack::{self, Coverage};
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
/// `safe`: the device's attic and trace.
pub fn sync_remote(
    data: &Path,
    own: Option<&Own>,
    remote: &mut dyn Remote,
    list: &mut RemoteList,
    push: bool,
    safe: &Safe,
) -> Result<Report> {
    let report = copy_remote(data, own, remote, list, push, safe);
    if let Ok(r) = &report {
        safe.trace_report("cloud", r);
    }
    report
}

fn copy_remote(
    data: &Path,
    own: Option<&Own>,
    remote: &mut dyn Remote,
    list: &mut RemoteList,
    push: bool,
    safe: &Safe,
) -> Result<Report> {
    list.refresh(remote)?;
    files::own_root(data)?;
    let mut report = Report::default();
    let mut here = files::files(data, None);
    let guard = |rel: &Path| match own {
        Some(o) => o.guard(rel),
        None => Ok(None),
    };
    // Remote files, grouped by name (two devices may upload the same name).
    let mut by_rel: BTreeMap<String, Vec<(String, u64)>> = BTreeMap::new();
    for (id, (rel, size)) in &list.files {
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
        let Some(rel) = safe_rel(rel_s) else { continue };
        let path = data.join(&rel);
        let is_pack = pack::is_pack(&rel);
        if !is_pack && cover.is_none() {
            cover = Some(Coverage::of_folder(data));
        }
        for (id, size) in variants {
            if *size == 0 {
                continue;
            }
            if !is_pack && cover.as_ref().is_some_and(|c| c.listed(&rel, *size)) {
                list.settled.insert(id.clone());
                continue;
            }
            match here.get(&rel).copied() {
                None => {
                    let theirs = remote.read(id)?;
                    let _own = guard(&rel)?;
                    files::write(data, &path, &theirs)?;
                    here.insert(rel.clone(), theirs.len() as u64);
                    report.pulled.push(rel.clone());
                }
                Some(n) if n == *size => {}
                Some(_) if list.settled.contains(id) => {}
                Some(_) => {
                    let theirs = remote.read(id)?;
                    let mine = files::read(&path)?;
                    // A remote copy that extends ours replaces it; else ours goes up as a kept copy.
                    let ours_up = if theirs.starts_with(&mine) {
                        let _own = guard(&rel)?;
                        files::write(data, &path, &theirs)?;
                        here.insert(rel.clone(), theirs.len() as u64);
                        report.pulled.push(rel.clone());
                        false
                    } else if mine.starts_with(&theirs) {
                        true
                    } else {
                        // Two contents under one name: both kept, on both sides.
                        let kept = beside(&path, &theirs);
                        if !kept.exists() {
                            let _own = guard(&rel)?;
                            files::write(data, &kept, &theirs)?;
                            here.insert(
                                kept.strip_prefix(data).unwrap_or(&kept).to_path_buf(),
                                theirs.len() as u64,
                            );
                        }
                        report.diverged.push(rel.clone());
                        true
                    };
                    if push && ours_up {
                        let up = rel_text(beside(&rel, &mine).as_path());
                        if !list.files.values().any(|(r, s)| r == &up && *s > 0) {
                            // The same name here too: both sides end with the same files.
                            let kept = beside(&path, &mine);
                            if !kept.exists() {
                                let _own = guard(&rel)?;
                                files::write(data, &kept, &mine)?;
                                here.insert(
                                    kept.strip_prefix(data).unwrap_or(&kept).to_path_buf(),
                                    mine.len() as u64,
                                );
                            }
                            let f = upload(remote, &up, &mine)?;
                            list.files.insert(f.id.clone(), (f.rel, f.size));
                            list.settled.insert(f.id);
                            report.pushed.push(PathBuf::from(&up));
                        }
                    }
                }
            }
            list.settled.insert(id.clone());
        }
    }
    let cover = Coverage::of_folder(data);
    if push {
        // An empty remote file (an upload that failed half-way) does not
        // count: ours goes up beside it.
        let names: BTreeSet<String> = list
            .files
            .values()
            .filter(|(_, size)| *size > 0)
            .map(|(r, _)| r.clone())
            .collect();
        for (rel, len) in &here {
            let name = rel_text(rel);
            if names.contains(&name) || cover.listed(rel, *len) {
                continue;
            }
            let bytes = files::read(&data.join(rel))?;
            let f = upload(remote, &name, &bytes)?;
            list.files.insert(f.id.clone(), (f.rel, f.size));
            list.settled.insert(f.id);
            report.pushed.push(rel.clone());
        }
    }
    for rel in here.keys().filter(|r| pack::is_pack(r)) {
        if let Ok(bytes) = files::read(&data.join(rel))
            && pack::manifest(&bytes).is_some_and(|(m, at)| at as u64 + m.len == bytes.len() as u64)
            && pack::verify(&bytes).is_none()
        {
            report.unverified.push(rel.clone());
        }
    }
    if !cover.is_empty() {
        remove_covered(data, own, remote, list, push, safe, &cover, &mut report)?;
    }
    Ok(report)
}

/// Whether the remote copy `id` of a pack holds what it lists (read once).
fn verified_remote(remote: &mut dyn Remote, list: &mut RemoteList, id: &str) -> bool {
    if list.verified.contains(id) {
        return true;
    }
    let ok = remote.read(id).is_ok_and(|b| pack::verify(&b).is_some());
    if ok {
        list.verified.insert(id.to_string());
    }
    ok
}

/// A pack holding `bytes` as `rel`, verified here and remotely.
fn held_on_both(
    data: &Path,
    remote: &mut dyn Remote,
    list: &mut RemoteList,
    cover: &Coverage,
    rel: &Path,
    bytes: &[u8],
) -> Option<PathBuf> {
    for p in cover.holding(rel, bytes) {
        let Ok(mine) = files::read(&data.join(p)) else {
            continue;
        };
        if pack::verify(&mine).is_none() {
            continue;
        }
        let name = rel_text(p);
        let ids: Vec<String> = list
            .files
            .iter()
            .filter(|(_, (r, s))| *r == name && *s == mine.len() as u64)
            .map(|(id, _)| id.clone())
            .collect();
        if ids.into_iter().any(|id| verified_remote(remote, list, &id)) {
            return Some(p.clone());
        }
    }
    None
}

/// Remove the files a pack verified on both sides holds byte for byte — here,
/// and remotely when the provider can delete — each kept in the attic first
/// and traced (§18, §20).
#[allow(clippy::too_many_arguments)]
fn remove_covered(
    data: &Path,
    own: Option<&Own>,
    remote: &mut dyn Remote,
    list: &mut RemoteList,
    push: bool,
    safe: &Safe,
    cover: &Coverage,
    report: &mut Report,
) -> Result<()> {
    let mut trace = Vec::new();
    let here = files::files(data, None);
    for (rel, len) in &here {
        if !cover.listed(rel, *len) {
            continue;
        }
        let bytes = files::read(&data.join(rel))?;
        let Some(p) = held_on_both(data, remote, list, cover, rel, &bytes) else {
            continue;
        };
        safe.keep(rel, &bytes)?;
        let _own = match own {
            Some(o) => o.guard(rel)?,
            None => None,
        };
        if std::fs::remove_file(data.join(rel)).is_ok() {
            trace.push(
                Trace::new("cloud", "removed", &rel_text(rel))
                    .bytes(&bytes)
                    .note(rel_text(&p)),
            );
            report.removed.push(rel.clone());
        }
    }
    if push && remote.can_delete() {
        let candidates: Vec<(String, PathBuf)> = list
            .files
            .iter()
            .filter_map(|(id, (r, s))| {
                let rel = safe_rel(r)?;
                cover.listed(&rel, *s).then(|| (id.clone(), rel))
            })
            .collect();
        for (id, rel) in candidates {
            let bytes = remote.read(&id)?;
            let Some(p) = held_on_both(data, remote, list, cover, &rel, &bytes) else {
                continue;
            };
            safe.keep(&rel, &bytes)?;
            remote.delete(&id)?;
            list.files.remove(&id);
            list.settled.remove(&id);
            trace.push(
                Trace::new("cloud", "removed_there", &rel_text(&rel))
                    .bytes(&bytes)
                    .note(rel_text(&p)),
            );
            report.removed_there.push(rel);
        }
    }
    safe.trace(&trace);
    Ok(())
}

/// Upload, then check the size the store reports.
fn upload(remote: &mut dyn Remote, rel: &str, bytes: &[u8]) -> Result<RemoteFile> {
    let f = remote.create(rel, bytes)?;
    if f.size != bytes.len() as u64 {
        return Err(Error::ShortUpload(rel.to_string()));
    }
    Ok(f)
}
