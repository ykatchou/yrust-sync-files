//! The tests every implementation should have (§16), on plain journal files.

use crate::*;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

fn tmp(tag: &str) -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("sync_files_{tag}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// A device's data folder and its mirror of `drive`.
fn device(root: &Path, name: &str, drive: &Path) -> (PathBuf, Mirror) {
    let data = root.join(name);
    fs::create_dir_all(&data).unwrap();
    let m = Mirror::new(drive, &data).own(Own::new(name, &data, "journal.lock"));
    (data, m)
}

/// A journal file written by `device` (the app's own writer would).
fn write_event(data: &Path, device: &str, seq: u32, body: &str) -> PathBuf {
    let rel = PathBuf::from(format!(
        "journal/{device}/20261204T1200000{seq:02}Z-{seq:06}.jsonl"
    ));
    let p = data.join(&rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, format!("{body}\n")).unwrap();
    rel
}

fn names(root: &Path) -> Vec<PathBuf> {
    files::files(root, None).into_keys().collect()
}

#[test]
fn two_devices_meet_through_the_folder() {
    let root = tmp("meet");
    let drive = root.join("drive");
    fs::create_dir_all(&drive).unwrap();
    let (a, ma) = device(&root, "mac-aaaa", &drive);
    let (b, mb) = device(&root, "phone-bbbb", &drive);
    write_event(&a, "mac-aaaa", 1, "{\"from\":\"mac\"}");
    write_event(&b, "phone-bbbb", 1, "{\"from\":\"phone\"}");
    assert_eq!(ma.sync().unwrap().pushed.len(), 1);
    let r = mb.sync().unwrap();
    assert_eq!((r.pulled.len(), r.pushed.len()), (1, 1));
    assert_eq!(ma.sync().unwrap().pulled.len(), 1);
    assert_eq!(names(&a), names(&b));
    assert_eq!(names(&a), names(&drive));
    // Twice in a row: nothing more.
    assert!(!ma.sync().unwrap().changed() && !mb.sync().unwrap().changed());
    assert_eq!(ma.compare().unwrap(), Compare::default());
    let s = ma.status();
    assert!(s.error.is_none() && s.last_sync.is_some());
}

#[test]
fn a_missing_folder_is_reported_never_created_and_caught_up() {
    let root = tmp("gone");
    let drive = root.join("drive");
    let (a, m) = device(&root, "mac-aaaa", &drive);
    write_event(&a, "mac-aaaa", 1, "{}");
    let e = m.sync().unwrap_err();
    assert!(e.contains("not found"), "{e}");
    assert_eq!(m.status().error.as_deref(), Some(e.as_str()), "recorded");
    assert!(!drive.exists(), "never created by a sync");
    fs::create_dir_all(&drive).unwrap();
    assert_eq!(m.sync().unwrap().pushed.len(), 1);
    assert!(m.status().error.is_none());
}

#[test]
fn messages_are_the_apps() {
    let root = tmp("msg");
    let (_, m) = device(&root, "mac-aaaa", &root.join("none"));
    let m = m.messages(|e| match e {
        Error::Missing(_) => "dossier introuvable".into(),
        other => other.to_string(),
    });
    assert_eq!(m.sync().unwrap_err(), "dossier introuvable");
    assert_eq!(m.status().error.as_deref(), Some("dossier introuvable"));
}

#[test]
fn the_folder_is_repaired_from_any_replica() {
    let root = tmp("repair");
    let drive = root.join("drive");
    fs::create_dir_all(&drive).unwrap();
    let (a, ma) = device(&root, "mac-aaaa", &drive);
    let (_, mb) = device(&root, "phone-bbbb", &drive);
    write_event(&a, "mac-aaaa", 1, "{}");
    ma.sync().unwrap();
    mb.sync().unwrap();
    fs::remove_dir_all(drive.join("journal")).unwrap();
    assert_eq!(mb.sync().unwrap().pushed.len(), 1, "B puts A's file back");
}

#[test]
fn never_shrinks_and_keeps_both_contents() {
    let root = tmp("shrink");
    let drive = root.join("drive");
    fs::create_dir_all(&drive).unwrap();
    let (a, m) = device(&root, "mac-aaaa", &drive);
    let rel = write_event(
        &a,
        "mac-aaaa",
        1,
        "{\"event\":1,\"pad\":\"xxxxxxxxxxxxxxxx\"}",
    );
    m.sync().unwrap();
    let full = fs::read(a.join(&rel)).unwrap();
    // A truncated copy in the folder, old enough not to be "being written".
    fs::write(drive.join(&rel), &full[..10]).unwrap();
    let old = SystemTime::now() - Duration::from_secs(120);
    fs::File::options()
        .write(true)
        .open(drive.join(&rel))
        .unwrap()
        .set_modified(old)
        .unwrap();
    assert_eq!(m.sync().unwrap().pushed, vec![rel.clone()]);
    assert_eq!(fs::read(drive.join(&rel)).unwrap(), full);
    // A recent truncated copy is left for later.
    fs::write(drive.join(&rel), &full[..10]).unwrap();
    assert_eq!(m.sync().unwrap().waiting, 1);
    // A longer copy that extends ours wins here.
    let longer = [full.as_slice(), b"{\"event\":2}\n"].concat();
    fs::write(drive.join(&rel), &longer).unwrap();
    assert_eq!(m.sync().unwrap().pulled, vec![rel.clone()]);
    assert_eq!(fs::read(a.join(&rel)).unwrap(), longer);
    // Another content under the same name: both kept, on both sides.
    fs::write(drive.join(&rel), b"{\"other\":true}\n").unwrap();
    assert_eq!(m.sync().unwrap().diverged, vec![rel.clone()]);
    assert_eq!(fs::read(a.join(&rel)).unwrap(), longer, "ours untouched");
    m.sync().unwrap();
    assert_eq!(names(&a).len(), 3, "the two kept copies cross over");
    assert_eq!(names(&a), names(&drive));
}

#[test]
fn a_root_gone_during_a_sync_is_never_recreated() {
    let root = tmp("vanish").join("app");
    let file = root.join("journal/dev-1/x.jsonl");
    assert!(matches!(
        files::write(&root, &file, b"{}\n"),
        Err(Error::Missing(_))
    ));
    assert!(!root.exists());
    fs::create_dir(&root).unwrap();
    files::write(&root, &file, b"{}\n").unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"{}\n");
}

#[test]
fn own_files_come_back_first_under_the_journal_lock() {
    let root = tmp("own");
    let drive = root.join("drive");
    fs::create_dir_all(&drive).unwrap();
    let (a, m) = device(&root, "mac-aaaa", &drive);
    write_event(&a, "mac-aaaa", 1, "{}");
    let (b, mb) = device(&root, "phone-bbbb", &drive);
    write_event(&b, "phone-bbbb", 1, "{}");
    m.sync().unwrap();
    mb.sync().unwrap();
    // A reinstall: same device id, empty data folder; only its own files.
    fs::remove_dir_all(a.join("journal")).unwrap();
    let r = m.pull_own().unwrap().unwrap();
    assert_eq!(r.pulled.len(), 1);
    assert!(r.pulled[0].starts_with("journal/mac-aaaa"));
    assert!(
        a.join("journal.lock").exists(),
        "written under the journal lock"
    );
    // Held by the app's writer: the sync waits; a try-sync skips.
    let held = DirLock::exclusive(&a, "sync.lock").unwrap();
    assert!(m.try_sync().is_none());
    assert!(m.pull_own().is_none());
    drop(held);
    assert_eq!(m.sync().unwrap().pulled.len(), 1, "then the other devices'");
}

#[test]
fn own_device_read_from_a_file() {
    let root = tmp("devfile");
    fs::write(root.join("device"), "mac-cccc\n").unwrap();
    let own = Own::from_file(root.join("device"), &root, "journal.lock");
    assert_eq!(own.device().as_deref(), Some("mac-cccc"));
    assert!(
        own.guard(Path::new("journal/mac-cccc/x.jsonl"))
            .unwrap()
            .is_some()
    );
    assert!(
        own.guard(Path::new("journal/other/x.jsonl"))
            .unwrap()
            .is_none()
    );
    assert!(
        Own::from_file(root.join("none"), &root, "j.lock")
            .device()
            .is_none()
    );
}

#[test]
fn state_elsewhere_than_the_data_folder() {
    let root = tmp("state");
    let drive = root.join("drive");
    fs::create_dir_all(&drive).unwrap();
    let (a, m) = device(&root, "mac-aaaa", &drive);
    let local = root.join("local");
    let m = m
        .state_dir(&local)
        .sync_lock("folder-sync.lock")
        .status_file("mirror.json");
    write_event(&a, "mac-aaaa", 1, "{}");
    m.sync().unwrap();
    assert!(local.join("mirror.json").exists() && local.join("folder-sync.lock").exists());
    assert!(
        !a.join("sync.json").exists(),
        "nothing of the state in the data folder"
    );
}

#[test]
fn folder_rules() {
    let root = tmp("rules");
    let (data, local) = (root.join("data"), root.join("local"));
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&local).unwrap();
    let own = [data.as_path(), local.as_path()];
    assert!(matches!(
        usable_folder("relative/path", &own),
        Err(FolderError::Relative(_))
    ));
    assert!(matches!(
        usable_folder(&data.join("sub").display().to_string(), &own),
        Err(FolderError::Overlap { .. })
    ));
    assert!(usable_folder(&local.join("sub").display().to_string(), &own).is_err());
    assert!(
        usable_folder(&root.display().to_string(), &own).is_err(),
        "nor holding it"
    );
    #[cfg(unix)]
    {
        let link = root.join("link");
        std::os::unix::fs::symlink(&data, &link).unwrap();
        assert!(
            usable_folder(&link.join("x").display().to_string(), &own).is_err(),
            "resolved paths"
        );
    }
    assert!(matches!(
        usable_folder(&root.join("no/such").display().to_string(), &own),
        Err(FolderError::Missing(_))
    ));
    let ok = usable_folder(&root.join("drive").display().to_string(), &own).unwrap();
    assert!(ok.is_dir(), "created: its parent exists");
}

/// A store without paths (as Android's document trees).
#[derive(Default)]
struct Mem(Mutex<BTreeMap<PathBuf, Vec<u8>>>);

impl Shared for Mem {
    fn describe(&self) -> String {
        "mem://drive/app".into()
    }
    fn reachable(&self) -> crate::Result<()> {
        Ok(())
    }
    fn files(&self) -> crate::Result<BTreeMap<PathBuf, u64>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.len() as u64))
            .collect())
    }
    fn read(&self, rel: &Path) -> crate::Result<Vec<u8>> {
        self.0
            .lock()
            .unwrap()
            .get(rel)
            .cloned()
            .ok_or_else(|| "missing".into())
    }
    fn write(&self, rel: &Path, bytes: &[u8]) -> crate::Result<()> {
        self.0
            .lock()
            .unwrap()
            .insert(rel.to_path_buf(), bytes.to_vec());
        Ok(())
    }
    fn exists(&self, rel: &Path) -> bool {
        self.0.lock().unwrap().contains_key(rel)
    }
    fn fresh(&self, _: &Path) -> bool {
        false
    }
}

#[test]
fn a_store_other_than_a_folder_syncs_the_same() {
    let root = tmp("store");
    let store: Arc<dyn Shared> = Arc::new(Mem::default());
    let (a, b) = (root.join("a"), root.join("b"));
    let (ma, mb) = (
        Mirror::with_shared(store.clone(), &a),
        Mirror::with_shared(store.clone(), &b),
    );
    write_event(&a, "mac-aaaa", 1, "{}");
    write_event(&b, "phone-bbbb", 1, "{}");
    ma.sync().unwrap();
    mb.sync().unwrap();
    ma.sync().unwrap();
    assert_eq!(names(&a), names(&b));
    assert_eq!(names(&a).len(), 2);
    assert_eq!(ma.folder, PathBuf::from("mem://drive/app"));
    assert_eq!(ma.compare().unwrap(), Compare::default());
}

/// An in-memory cloud: a list of files, append-only.
#[derive(Default)]
struct Fake {
    files: Vec<(RemoteFile, Vec<u8>)>,
    reads: usize,
    fail: bool,
}

impl Remote for Fake {
    fn start_token(&mut self) -> crate::Result<String> {
        if self.fail {
            return Err("offline".into());
        }
        Ok(self.files.len().to_string())
    }
    fn list_all(&mut self) -> crate::Result<Vec<RemoteFile>> {
        Ok(self.files.iter().map(|(f, _)| f.clone()).collect())
    }
    fn changes(&mut self, token: &str) -> crate::Result<(Vec<Change>, String)> {
        if self.fail {
            return Err("offline".into());
        }
        let from: usize = token.parse().map_err(|_| "bad token")?;
        Ok((
            self.files[from.min(self.files.len())..]
                .iter()
                .map(|(f, _)| Change::File(f.clone()))
                .collect(),
            self.files.len().to_string(),
        ))
    }
    fn read(&mut self, id: &str) -> crate::Result<Vec<u8>> {
        self.reads += 1;
        self.files
            .iter()
            .find(|(f, _)| f.id == id)
            .map(|(_, b)| b.clone())
            .ok_or_else(|| "no such file".into())
    }
    fn create(&mut self, rel: &str, bytes: &[u8]) -> crate::Result<RemoteFile> {
        let f = RemoteFile {
            id: format!("id{}", self.files.len()),
            rel: rel.into(),
            size: bytes.len() as u64,
        };
        self.files.push((f.clone(), bytes.to_vec()));
        Ok(f)
    }
}

#[test]
fn two_devices_meet_through_the_cloud_and_ids_are_compared_once() {
    let root = tmp("cloud");
    let mut cloud = Fake::default();
    let (a, b) = (root.join("a"), root.join("b"));
    let (mut la, mut lb) = (RemoteList::default(), RemoteList::default());
    write_event(&a, "mac-aaaa", 1, "{}");
    assert_eq!(
        sync_remote(&a, None, &mut cloud, &mut la, true)
            .unwrap()
            .pushed
            .len(),
        1
    );
    assert_eq!(
        sync_remote(&b, None, &mut cloud, &mut lb, true)
            .unwrap()
            .pulled
            .len(),
        1
    );
    write_event(&b, "phone-bbbb", 1, "{}");
    sync_remote(&b, None, &mut cloud, &mut lb, true).unwrap();
    sync_remote(&a, None, &mut cloud, &mut la, true).unwrap();
    assert_eq!(names(&a), names(&b));
    let reads = cloud.reads;
    assert!(
        !sync_remote(&a, None, &mut cloud, &mut la, true)
            .unwrap()
            .changed()
    );
    assert_eq!(cloud.reads, reads, "nothing new: nothing read");
}

#[test]
fn a_wiped_cloud_is_refilled() {
    let root = tmp("wiped");
    let a = root.join("a");
    let mut la = RemoteList::default();
    write_event(&a, "mac-aaaa", 1, "{}");
    write_event(&a, "mac-aaaa", 2, "{}");
    sync_remote(&a, None, &mut Fake::default(), &mut la, true).unwrap();
    la.full_at = None;
    assert_eq!(
        sync_remote(&a, None, &mut Fake::default(), &mut la, true)
            .unwrap()
            .pushed
            .len(),
        2
    );
}

#[test]
fn differing_remote_contents_are_both_kept() {
    let root = tmp("cdiff");
    let a = root.join("a");
    let mut cloud = Fake::default();
    let mut la = RemoteList::default();
    let rel = write_event(&a, "mac-aaaa", 1, "{\"mine\":true}");
    cloud
        .create(&files::rel_text(&rel), b"{\"other\":true}\n")
        .unwrap();
    let r = sync_remote(&a, None, &mut cloud, &mut la, true).unwrap();
    assert_eq!(r.diverged, vec![rel.clone()]);
    assert_eq!(names(&a).len(), 3, "ours, theirs kept, ours kept");
    let reads = cloud.reads;
    sync_remote(&a, None, &mut cloud, &mut la, true).unwrap();
    assert_eq!(cloud.reads, reads, "an id is compared once");
    let remote: std::collections::BTreeSet<String> =
        cloud.files.iter().map(|(f, _)| f.rel.clone()).collect();
    let local: std::collections::BTreeSet<String> =
        names(&a).iter().map(|p| files::rel_text(p)).collect();
    assert_eq!(remote, local, "same files on both sides");
}

#[test]
fn a_longer_remote_copy_wins_and_unsafe_names_are_ignored() {
    let root = tmp("clong");
    let a = root.join("a");
    let mut cloud = Fake::default();
    let rel = write_event(&a, "mac-aaaa", 1, "{}");
    let longer = [fs::read(a.join(&rel)).unwrap().as_slice(), b"{\"v\":1}\n"].concat();
    cloud.create(&files::rel_text(&rel), &longer).unwrap();
    cloud.create("journal/../../evil.jsonl", b"x\n").unwrap();
    cloud.create("elsewhere/x.jsonl", b"x\n").unwrap();
    let r = sync_remote(&a, None, &mut cloud, &mut RemoteList::default(), true).unwrap();
    assert_eq!(r.pulled, vec![rel.clone()]);
    assert_eq!(fs::read(a.join(&rel)).unwrap(), longer);
    assert!(!root.join("evil.jsonl").exists());
    assert_eq!(names(&a).len(), 1);
}

#[test]
fn an_offline_cloud_is_an_error_without_harm() {
    let root = tmp("off");
    let a = root.join("a");
    write_event(&a, "mac-aaaa", 1, "{}");
    let mut cloud = Fake {
        fail: true,
        ..Default::default()
    };
    assert!(sync_remote(&a, None, &mut cloud, &mut RemoteList::default(), true).is_err());
    assert_eq!(names(&a).len(), 1);
}

#[test]
fn a_short_upload_is_an_error() {
    struct Short;
    impl Remote for Short {
        fn start_token(&mut self) -> crate::Result<String> {
            Ok("0".into())
        }
        fn list_all(&mut self) -> crate::Result<Vec<RemoteFile>> {
            Ok(Vec::new())
        }
        fn changes(&mut self, _: &str) -> crate::Result<(Vec<Change>, String)> {
            Ok((Vec::new(), "0".into()))
        }
        fn read(&mut self, _: &str) -> crate::Result<Vec<u8>> {
            Err("none".into())
        }
        fn create(&mut self, rel: &str, _: &[u8]) -> crate::Result<RemoteFile> {
            Ok(RemoteFile {
                id: "x".into(),
                rel: rel.into(),
                size: 1,
            })
        }
    }
    let root = tmp("short");
    let a = root.join("a");
    write_event(&a, "mac-aaaa", 1, "{\"long enough\":true}");
    assert!(matches!(
        sync_remote(&a, None, &mut Short, &mut RemoteList::default(), true),
        Err(Error::ShortUpload(_))
    ));
}

#[test]
fn the_remote_list_flattens_into_an_apps_state() {
    #[derive(serde::Serialize, serde::Deserialize, Default)]
    struct State {
        account: String,
        #[serde(flatten)]
        list: RemoteList,
    }
    let mut s = State {
        account: "me".into(),
        ..Default::default()
    };
    s.list.token = Some("7".into());
    s.list
        .files
        .insert("id1".into(), ("journal/a/x.jsonl".into(), 3));
    let json = serde_json::to_value(&s).unwrap();
    assert_eq!(json["token"], "7");
    assert_eq!(json["files"]["id1"][1], 3);
    let back: State = serde_json::from_value(json).unwrap();
    assert_eq!(back.list, s.list);
}

#[test]
fn hash_names_and_labels() {
    assert_eq!(short_hash(b"a"), "8601ec8c");
    assert_eq!(
        beside(Path::new("journal/d/x-000001.jsonl"), b"a"),
        PathBuf::from("journal/d/x-000001~8601ec8c.jsonl")
    );
    assert!(in_cloud(Path::new(
        "/Users/x/Library/CloudStorage/GoogleDrive-x/My Drive/app"
    )));
    assert!(!in_cloud(Path::new("/Users/x/.app")));
    assert_eq!(
        short_label(Path::new("/storage/emulated/0/Autosync/app")),
        "Phone/Autosync/app"
    );
    assert!(safe_rel("journal/d/x.jsonl").is_some());
    assert!(safe_rel("journal/d/.x.jsonl").is_none());
    assert!(safe_rel("journal/../x.jsonl").is_none());
}

#[test]
fn atomic_writes_leave_no_temp_file() {
    let d = tmp("atomic");
    let p = d.join("f.json");
    write_atomic(&p, b"one").unwrap();
    write_atomic(&p, b"two").unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), "two");
    assert_eq!(fs::read_dir(&d).unwrap().count(), 1);
}
