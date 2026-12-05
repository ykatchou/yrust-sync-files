//! Packs (§18), the attic and the trace (§20): fewer files, and no sync —
//! however bad — can lose an event.

mod common;

use common::*;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use sync_files::pack::{self, Coverage};
use sync_files::{Journal, Mirror, Own, Policy, RemoteList, Safe, Shared, files, sync_remote};

/// Pack as soon as there are 3 files (no age needed), merge 2 packs.
fn eager() -> Policy {
    Policy {
        min_files: 3,
        min_age: Duration::ZERO,
        merge_at: 2,
    }
}

struct Dev {
    name: String,
    data: PathBuf,
    local: PathBuf,
}

impl Dev {
    fn new(root: &Path, name: &str) -> Self {
        let d = Self {
            name: name.into(),
            data: root.join(name),
            local: root.join(format!("{name}.local")),
        };
        fs::create_dir_all(&d.data).unwrap();
        d
    }
    fn journal(&self) -> Journal {
        Journal::new(&self.data, &self.local)
    }
    fn safe(&self) -> Safe {
        Safe::new(&self.local)
    }
    fn mirror(&self, drive: &Path) -> Mirror {
        Mirror::new(drive, &self.data)
            .state_dir(&self.local)
            .own(self.journal().own(&self.name))
    }
    fn mirror_on(&self, shared: Arc<dyn Shared>) -> Mirror {
        Mirror::with_shared(shared, &self.data)
            .state_dir(&self.local)
            .own(self.journal().own(&self.name))
    }
    /// `n` batches of one event.
    fn write(&self, n: usize) {
        for _ in 0..n {
            self.journal()
                .append(&self.name, 1, |seq, _| {
                    Ok((format!("{}\n", json!({"id": format!("e-{}-{seq}", self.name), "device": self.name, "seq": seq})), ()))
                })
                .unwrap();
        }
    }
    fn ids(&self) -> Vec<String> {
        ids_of(&self.journal())
    }
    fn pack(&self) -> Option<PathBuf> {
        self.journal().pack(&self.name, &eager()).unwrap()
    }
    fn plain(&self) -> usize {
        names(&self.data)
            .iter()
            .filter(|p| !pack::is_pack(p))
            .count()
    }
}

fn ids_of(j: &Journal) -> Vec<String> {
    let mut v: Vec<String> = j
        .read(|e: &Value| e["id"].as_str().unwrap_or(""))
        .events
        .iter()
        .filter_map(|e| Some(e["id"].as_str()?.to_string()))
        .collect();
    v.sort();
    v
}

fn packs(root: &Path) -> Vec<PathBuf> {
    names(root)
        .into_iter()
        .filter(|p| pack::is_pack(p))
        .collect()
}

fn actions(safe: &Safe, action: &str) -> Vec<String> {
    safe.read_trace()
        .into_iter()
        .filter(|t| t.action == action)
        .map(|t| t.file)
        .collect()
}

// ---------- Building ----------

#[test]
fn a_pack_holds_its_files_byte_for_byte_and_removes_nothing() {
    let root = tmp("pbuild");
    let a = Dev::new(&root, "a");
    a.write(5);
    let before = a.ids();
    let p = a.pack().expect("a pack");
    let bytes = fs::read(&p).unwrap();
    let m = pack::verify(&bytes).expect("verified");
    assert_eq!(m.files.len(), 5);
    assert_eq!(m.last_seq, 5);
    assert_eq!(
        a.plain(),
        5,
        "the files stay until a sync has the pack on both sides"
    );
    assert_eq!(a.ids(), before);
    assert_eq!(a.journal().last_seq("a"), 5);
    assert_eq!(actions(&a.safe(), "packed").len(), 1);
    assert_eq!(actions(&a.safe(), "covered").len(), 5);
    // The same files again: the same pack, already there.
    assert!(a.pack().is_none());
    assert_eq!(packs(&a.data).len(), 1);
}

#[test]
fn not_enough_files_no_pack() {
    let root = tmp("pfew");
    let a = Dev::new(&root, "a");
    a.write(2);
    assert!(a.pack().is_none());
    let old = Policy {
        min_files: 1,
        min_age: Duration::from_secs(3600),
        merge_at: 8,
    };
    a.write(3);
    assert!(
        a.journal().pack("a", &old).unwrap().is_none(),
        "files younger than min_age stay"
    );
}

#[test]
fn merged_packs_keep_every_entry_at_its_new_offset() {
    let root = tmp("pmerge");
    let drive = drive(&root);
    let a = Dev::new(&root, "a");
    a.write(3);
    a.pack().unwrap();
    a.mirror(&drive).sync().unwrap();
    a.write(3);
    a.pack().unwrap();
    a.mirror(&drive).sync().unwrap();
    assert_eq!(packs(&a.data).len(), 2);
    let merged = a.pack().expect("merged");
    let m = pack::verify(&fs::read(&merged).unwrap()).expect("verified");
    assert_eq!(m.files.len(), 6, "the files of both packs");
    assert_eq!(m.last_seq, 6);
    a.mirror(&drive).sync().unwrap();
    assert_eq!(
        packs(&a.data),
        vec![merged.strip_prefix(&a.data).unwrap().to_path_buf()]
    );
    assert_eq!(a.plain(), 0);
    assert_eq!(a.ids().len(), 6);
    assert_eq!(a.journal().last_seq("a"), 6);
    a.write(1);
    assert_eq!(a.journal().last_seq("a"), 7);
}

#[test]
fn a_damaged_pack_is_not_verified() {
    let root = tmp("pdamage");
    let a = Dev::new(&root, "a");
    a.write(4);
    let bytes = fs::read(a.pack().unwrap()).unwrap();
    assert!(pack::verify(&bytes).is_some());
    let mut flipped = bytes.clone();
    let n = flipped.len();
    flipped[n - 3] ^= 1;
    assert!(pack::verify(&flipped).is_none());
    assert!(pack::verify(&bytes[..n - 1]).is_none());
    let mut longer = bytes.clone();
    longer.push(b'\n');
    assert!(pack::verify(&longer).is_none());
    let mut c = Coverage::default();
    assert!(!c.add(Path::new("journal/a/pack-000004-x.jsonl"), &flipped));
    assert!(c.is_empty());
}

// ---------- Through a folder ----------

#[test]
fn files_go_once_the_pack_is_verified_on_both_sides_and_stay_in_the_attic() {
    let root = tmp("pfolder");
    let drive = drive(&root);
    let (a, b) = (Dev::new(&root, "a"), Dev::new(&root, "b"));
    a.write(5);
    a.mirror(&drive).sync().unwrap();
    b.mirror(&drive).sync().unwrap();
    assert_eq!(b.ids().len(), 5);
    a.pack().unwrap();
    let r = a.mirror(&drive).sync().unwrap();
    assert_eq!(r.removed.len(), 5);
    assert_eq!(r.removed_there.len(), 5);
    assert_eq!(a.plain(), 0);
    assert_eq!(names(&drive).len(), 1, "the drive holds the pack only");
    assert_eq!(
        a.safe().kept().len(),
        5,
        "every removed file is in the attic"
    );
    assert_eq!(actions(&a.safe(), "removed").len(), 5);
    assert_eq!(actions(&a.safe(), "removed_there").len(), 5);
    // B gets the pack, and files its own copies away.
    let r = b.mirror(&drive).sync().unwrap();
    assert_eq!(r.pulled.len(), 1);
    assert_eq!(r.removed.len(), 5);
    assert_eq!(b.plain(), 0);
    assert_eq!(b.ids().len(), 5);
    assert_eq!(b.safe().kept().len(), 5);
    // A new device gets the pack only.
    let c = Dev::new(&root, "c");
    let r = c.mirror(&drive).sync().unwrap();
    assert_eq!(r.pulled.len(), 1);
    assert_eq!(c.ids().len(), 5);
    // Stable: one more round does nothing.
    for d in [&a, &b, &c] {
        let r = d.mirror(&drive).sync().unwrap();
        assert!(
            !r.changed() && r.removed.is_empty() && r.removed_there.is_empty(),
            "{r:?}"
        );
    }
}

#[test]
fn a_pack_on_one_side_only_removes_nothing() {
    let root = tmp("ponly");
    let drive = drive(&root);
    let a = Dev::new(&root, "a");
    a.write(4);
    a.mirror(&drive).sync().unwrap();
    a.pack().unwrap();
    // A pull does not push the pack: it is here only.
    let r = a.mirror(&drive).pull().unwrap();
    assert!(r.removed.is_empty() && r.removed_there.is_empty());
    assert_eq!(a.plain(), 4);
    assert_eq!(names(&drive).len(), 4);
}

#[test]
fn a_damaged_pack_on_the_drive_removes_nothing_anywhere() {
    let root = tmp("pbaddrive");
    let drive = drive(&root);
    let (a, b) = (Dev::new(&root, "a"), Dev::new(&root, "b"));
    a.write(4);
    a.mirror(&drive).sync().unwrap();
    b.mirror(&drive).sync().unwrap();
    let p = a.pack().unwrap();
    let rel = p.strip_prefix(&a.data).unwrap().to_path_buf();
    // The sync app delivered a damaged copy (same length).
    let mut bad = fs::read(&p).unwrap();
    let n = bad.len();
    bad[n - 5] ^= 0x20;
    put(&drive, &rel, &bad);
    let r = a.mirror(&drive).sync().unwrap();
    assert!(r.removed.is_empty() && r.removed_there.is_empty(), "{r:?}");
    assert_eq!(a.plain(), 4);
    assert_eq!(names(&drive).len(), 5);
    // B takes the damaged pack: it covers nothing, B keeps its files.
    let r = b.mirror(&drive).sync().unwrap();
    assert!(r.removed.is_empty());
    assert_eq!(b.plain(), 4);
    assert_eq!(b.ids().len(), 4);
    assert_eq!(
        b.mirror(&drive).status().unverified,
        vec![files::rel_text(&rel)]
    );
    assert_eq!(actions(&b.safe(), "unverified").len(), 1);
    b.mirror(&drive).sync().unwrap();
    assert_eq!(
        actions(&b.safe(), "unverified").len(),
        1,
        "traced once, not at every sync"
    );
}

#[test]
fn a_store_that_cannot_remove_keeps_its_files() {
    struct NoRemove(Arc<Mem>);
    impl Shared for NoRemove {
        fn describe(&self) -> String {
            self.0.describe()
        }
        fn reachable(&self) -> sync_files::Result<()> {
            self.0.reachable()
        }
        fn files(&self) -> sync_files::Result<std::collections::BTreeMap<PathBuf, u64>> {
            self.0.files()
        }
        fn read(&self, rel: &Path) -> sync_files::Result<Vec<u8>> {
            self.0.read(rel)
        }
        fn write(&self, rel: &Path, bytes: &[u8]) -> sync_files::Result<()> {
            self.0.write(rel, bytes)
        }
        fn exists(&self, rel: &Path) -> bool {
            self.0.exists(rel)
        }
        fn fresh(&self, rel: &Path) -> bool {
            self.0.fresh(rel)
        }
    }
    let root = tmp("pnoremove");
    let mem = Arc::new(Mem::default());
    let a = Dev::new(&root, "a");
    a.write(4);
    let m = a.mirror_on(Arc::new(NoRemove(mem.clone())));
    m.sync().unwrap();
    a.pack().unwrap();
    let r = m.sync().unwrap();
    assert_eq!(
        r.removed.len(),
        4,
        "here, the pack is verified on both sides"
    );
    assert!(r.removed_there.is_empty());
    assert_eq!(mem.names().len(), 5);
    // Not copied back: the pack carries them.
    let r = m.sync().unwrap();
    assert!(!r.changed(), "{r:?}");
    assert_eq!(a.plain(), 0);
}

#[test]
fn the_attic_puts_everything_back() {
    let root = tmp("prestore");
    let drive = drive(&root);
    let a = Dev::new(&root, "a");
    a.write(5);
    a.mirror(&drive).sync().unwrap();
    a.pack().unwrap();
    a.mirror(&drive).sync().unwrap();
    assert_eq!(a.plain(), 0);
    // The worst: every pack lost, here and on the drive.
    for p in packs(&a.data) {
        fs::remove_file(a.data.join(&p)).unwrap();
        fs::remove_file(drive.join(&p)).unwrap();
    }
    assert!(a.ids().is_empty());
    let back = a.safe().restore(&a.data).unwrap();
    assert_eq!(back.len(), 5);
    assert_eq!(a.ids().len(), 5);
    assert_eq!(
        a.safe().restore(&a.data).unwrap().len(),
        0,
        "nothing replaced"
    );
    a.mirror(&drive).sync().unwrap();
    assert_eq!(names(&drive).len(), 5);
}

#[test]
fn the_attic_keeps_two_contents_under_one_name() {
    let root = tmp("pattic");
    let safe = Safe::new(root.join("local"));
    let rel = Path::new("journal/a/x.jsonl");
    safe.keep(rel, b"one\n").unwrap();
    safe.keep(rel, b"one\n").unwrap();
    safe.keep(rel, b"two!\n").unwrap();
    let kept = safe.kept();
    assert_eq!(kept.len(), 2);
    assert_eq!(fs::read(safe.attic().join(rel)).unwrap(), b"one\n");
}

#[test]
fn the_trace_says_what_each_sync_did() {
    let root = tmp("ptrace");
    let drive = drive(&root);
    let (a, b) = (Dev::new(&root, "a"), Dev::new(&root, "b"));
    a.write(2);
    a.mirror(&drive).sync().unwrap();
    b.mirror(&drive).sync().unwrap();
    assert_eq!(actions(&a.safe(), "pushed").len(), 2);
    assert_eq!(actions(&b.safe(), "pulled").len(), 2);
    // An error is traced once, not at every attempt.
    let gone = root.join("nowhere");
    for _ in 0..3 {
        assert!(a.mirror(&gone).sync().is_err());
    }
    let errors: Vec<_> = a
        .safe()
        .read_trace()
        .into_iter()
        .filter(|t| t.action == "error")
        .collect();
    assert_eq!(errors.len(), 1);
    assert!(errors[0].ts <= chrono::Utc::now());
}

#[test]
fn a_device_never_loses_an_event_it_could_read() {
    // Packs, merges, damaged copies, a drive emptied by a person: every
    // device can read, at every step, at least what it could read before.
    let root = tmp("pnoloss");
    let drive = drive(&root);
    let devs: Vec<Dev> = ["a", "b", "c"].iter().map(|n| Dev::new(&root, n)).collect();
    let mut rng = Rng::new(7);
    let mut seen: Vec<Vec<String>> = vec![Vec::new(); 3];
    for step in 0..300 {
        let i = rng.below(3);
        let d = &devs[i];
        match rng.below(10) {
            0..3 => d.write(1 + rng.below(3)),
            3..6 => {
                let _ = d.mirror(&drive).sync();
            }
            6 => {
                let _ = d.pack();
            }
            7 => {
                // The sync app damaged a file of the drive (same length).
                let all = names(&drive);
                if let Some(rel) = all.get(rng.below(all.len().max(1))) {
                    let p = drive.join(rel);
                    let mut b = fs::read(&p).unwrap();
                    let k = rng.below(b.len());
                    b[k] ^= 0x01;
                    fs::write(&p, &b).unwrap();
                }
            }
            8 => {
                // A person removed a file of the drive.
                let all = names(&drive);
                if let Some(rel) = all.get(rng.below(all.len().max(1))) {
                    let _ = fs::remove_file(drive.join(rel));
                }
            }
            _ => {
                let _ = d.mirror(&drive).pull();
            }
        }
        for (k, d) in devs.iter().enumerate() {
            let now = d.ids();
            for id in &seen[k] {
                assert!(now.contains(id), "step {step}: {} lost {id}", d.name);
            }
            seen[k] = now;
        }
    }
}

// ---------- Through a cloud API ----------

#[test]
fn the_cloud_carries_the_pack_and_deletes_only_when_it_can() {
    for deletable in [false, true] {
        let root = tmp("pcloud");
        let mut cloud = FakeCloud {
            deletable,
            ..Default::default()
        };
        let (a, b) = (Dev::new(&root, "a"), Dev::new(&root, "b"));
        let (mut la, mut lb) = (RemoteList::default(), RemoteList::default());
        let own = Own::new("a", &a.local, "journal.lock");
        a.write(5);
        sync_remote(&a.data, Some(&own), &mut cloud, &mut la, true, &a.safe()).unwrap();
        b.write(1);
        sync_remote(&b.data, None, &mut cloud, &mut lb, true, &b.safe()).unwrap();
        a.pack().unwrap();
        let r = sync_remote(&a.data, Some(&own), &mut cloud, &mut la, true, &a.safe()).unwrap();
        assert_eq!(r.pushed.len(), 1 + 1 - 1, "the pack (b's file came before)");
        assert_eq!(r.removed.len(), 5);
        assert_eq!(r.removed_there.len(), if deletable { 5 } else { 0 });
        assert_eq!(a.safe().kept().len(), 5);
        assert_eq!(cloud.rels().len(), if deletable { 2 } else { 7 });
        // Not brought back here.
        let r = sync_remote(&a.data, Some(&own), &mut cloud, &mut la, true, &a.safe()).unwrap();
        assert!(!r.changed(), "{r:?}");
        assert_eq!(a.plain(), 1);
        // B files its copies away; a new device gets only the pack.
        let r = sync_remote(&b.data, None, &mut cloud, &mut lb, true, &b.safe()).unwrap();
        assert_eq!(r.removed.len(), 5);
        assert_eq!(b.ids().len(), 6);
        let c = Dev::new(&root, "c");
        let r = sync_remote(
            &c.data,
            None,
            &mut cloud,
            &mut RemoteList::default(),
            true,
            &c.safe(),
        )
        .unwrap();
        assert_eq!(r.pulled.len(), 2);
        assert_eq!(c.ids().len(), 6);
        assert!(c.safe().kept().is_empty());
    }
}

#[test]
fn a_damaged_pack_in_the_cloud_removes_nothing() {
    let root = tmp("pcloudbad");
    let mut cloud = FakeCloud {
        deletable: true,
        ..Default::default()
    };
    let a = Dev::new(&root, "a");
    let mut la = RemoteList::default();
    a.write(4);
    sync_remote(&a.data, None, &mut cloud, &mut la, true, &a.safe()).unwrap();
    let p = a.pack().unwrap();
    let rel = files::rel_text(p.strip_prefix(&a.data).unwrap());
    let mut bad = fs::read(&p).unwrap();
    let n = bad.len();
    bad[n - 4] ^= 0x01;
    // Someone else uploaded a damaged copy of the same pack first.
    cloud.create(&rel, &bad).unwrap();
    let r = sync_remote(&a.data, None, &mut cloud, &mut la, true, &a.safe()).unwrap();
    assert!(r.removed.is_empty() && r.removed_there.is_empty(), "{r:?}");
    assert_eq!(a.plain(), 4);
    assert_eq!(cloud.rels().len(), 5);
}

use sync_files::Remote;
