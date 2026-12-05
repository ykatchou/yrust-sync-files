//! Transport through a cloud API (§17): the journal replicated in a store
//! whose files have ids and are uploaded whole (Google Drive's
//! `appDataFolder`…), so that a device needs no sync app nor folder.
//!
//! - remote files are only ever **created**, never updated nor deleted; a
//!   remote file (an id) is immutable, so each one is examined once
//!   (`settled`);
//! - a remote file this device lacks is downloaded; a local file whose name
//!   is missing remotely is uploaded — of every device;
//! - same name, different content: a remote copy that extends ours replaces
//!   ours; otherwise both are kept, on both sides (`<name>~<hash>.jsonl`);
//! - the remote list is kept between syncs ([`RemoteList`], in the app's
//!   state file) and updated incrementally, with a whole listing once a day.
//!
//! The provider itself (HTTP, sign-in) is the app's: a [`Remote`].

use crate::error::{Error, Result};
use crate::files::{self, beside, rel_text};
use crate::mirror::{Own, Report};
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

/// A cloud store: list, read, create — never update or delete.
pub trait Remote {
    /// A token marking "now" for `changes`.
    fn start_token(&mut self) -> Result<String>;
    fn list_all(&mut self) -> Result<Vec<RemoteFile>>;
    /// Changes since `token`, and the token to use next.
    fn changes(&mut self, token: &str) -> Result<(Vec<Change>, String)>;
    fn read(&mut self, id: &str) -> Result<Vec<u8>>;
    /// Upload a new file (never replaces one).
    fn create(&mut self, rel: &str, bytes: &[u8]) -> Result<RemoteFile>;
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
/// `own`: this device's folder and journal lock (files brought into it).
pub fn sync_remote(
    data: &Path,
    own: Option<&Own>,
    remote: &mut dyn Remote,
    list: &mut RemoteList,
    push: bool,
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
    for (rel_s, variants) in &by_rel {
        let Some(rel) = safe_rel(rel_s) else { continue };
        let path = data.join(&rel);
        for (id, size) in variants {
            if *size == 0 {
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
    if push {
        // An empty remote file (an upload that failed half-way) does not
        // count: ours goes up beside it.
        let names: BTreeSet<String> = list
            .files
            .values()
            .filter(|(_, size)| *size > 0)
            .map(|(r, _)| r.clone())
            .collect();
        for rel in here.keys() {
            let name = rel_text(rel);
            if names.contains(&name) {
                continue;
            }
            let bytes = files::read(&data.join(rel))?;
            let f = upload(remote, &name, &bytes)?;
            list.files.insert(f.id.clone(), (f.rel, f.size));
            list.settled.insert(f.id);
            report.pushed.push(rel.clone());
        }
    }
    Ok(report)
}

/// Upload, then check the size the store reports.
fn upload(remote: &mut dyn Remote, rel: &str, bytes: &[u8]) -> Result<RemoteFile> {
    let f = remote.create(rel, bytes)?;
    if f.size != bytes.len() as u64 {
        return Err(Error::ShortUpload(rel.to_string()));
    }
    Ok(f)
}
