//! Packs (§18), the attic and the trace (§20): fewer files, and no sync —
//! however bad — can lose an event.

mod common;

use common::*;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use sync_files::pack::{self, Coverage};
use sync_files::{Journal, Mirror, Own, Policy, RemoteList, Safe, Shared, files, sync_remote};

/// Pack without waiting for files to travel.
fn eager() -> Policy {
    Policy {
        min_age: Duration::ZERO,
        ..Policy::default()
    }
}

/// Tomorrow: today's files are of a past day.
fn tomorrow() -> SystemTime {
    SystemTime::now() + DAY
}

const DAY: Duration = Duration::from_secs(86_400);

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
    /// Pack as tomorrow: today's files make one pack.
    fn pack(&self) -> Option<PathBuf> {
        let mut v = self.pack_at(tomorrow());
        assert!(v.len() <= 1, "{v:?}");
        v.pop()
    }
    fn pack_at(&self, now: SystemTime) -> Vec<PathBuf> {
        self.journal().pack_at(&self.name, &eager(), now).unwrap()
    }
    /// A batch file of `day` (`YYYYMMDD`) holding the event `seq`, written
    /// that day: a pack made "as if it were" a later day finds it old
    /// enough, whatever today's date is.
    fn put(&self, day: &str, seq: u64) {
        let dir = self.data.join("journal").join(&self.name);
        fs::create_dir_all(&dir).unwrap();
        let line = json!({"id": format!("e-{}-{seq}", self.name), "device": self.name, "seq": seq});
        let path = dir.join(format!("{day}T120000000Z-{seq:06}.jsonl"));
        fs::write(&path, format!("{line}\n")).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(at(day))
            .unwrap();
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
fn today_and_lone_days_make_no_pack() {
    let root = tmp("pfew");
    let a = Dev::new(&root, "a");
    a.write(3);
    assert!(
        a.journal()
            .pack_at("a", &eager(), SystemTime::now())
            .unwrap()
            .is_empty(),
        "the day is not over"
    );
    let slow = Policy {
        min_age: 2 * DAY,
        ..Policy::default()
    };
    assert!(
        a.journal()
            .pack_at("a", &slow, tomorrow())
            .unwrap()
            .is_empty(),
        "files younger than min_age stay"
    );
    let b = Dev::new(&root, "b");
    b.put("20261201", 1);
    b.put("20261202", 2);
    assert!(
        b.pack_at(at("20261210")).is_empty(),
        "one file of its day already"
    );
}

/// Noon UTC of `day` (`YYYYMMDD`).
fn at(day: &str) -> SystemTime {
    let d = chrono::NaiveDate::parse_from_str(day, "%Y%m%d").unwrap();
    d.and_hms_opt(12, 0, 0).unwrap().and_utc().into()
}

fn listed(p: &Path) -> Vec<String> {
    let m = pack::verify(&fs::read(p).unwrap()).expect("verified");
    m.files
        .iter()
        .map(|f| f.0.rsplit('/').next().unwrap()[..8].to_string())
        .collect()
}

#[test]
fn one_pack_per_past_day_then_one_per_month_once_it_is_thirty_days_old() {
    let root = tmp("pdays");
    let drive = drive(&root);
    let a = Dev::new(&root, "a");
    let mut seq = 0;
    for day in [
        "20261005", "20261020", "20261020", "20261108", "20261108", "20261109", "20261109",
        "20261109", "20261110",
    ] {
        seq += 1;
        a.put(day, seq);
    }
    // On December 9, October is over for more than 30 days; November is not.
    let mut made: Vec<Vec<String>> = a
        .pack_at(at("20261209"))
        .iter()
        .map(|p| listed(p))
        .collect();
    made.sort();
    assert_eq!(
        made,
        vec![
            vec!["20261005".to_string(), "20261020".into(), "20261020".into()],
            vec!["20261108".to_string(), "20261108".into()],
            vec!["20261109".to_string(), "20261109".into(), "20261109".into()],
        ],
        "October in one pack (its lone Oct 5 file with it), November 8 and 9 in their day's; November 10 alone stays"
    );
    a.mirror(&drive).sync().unwrap();
    assert_eq!(a.plain(), 1, "Nov 10, alone in its day");
    // November's days wait, however old each one gets, until the month has
    // been over for more than 30 days…
    assert!(a.pack_at(at("20261212")).is_empty());
    assert!(a.pack_at(at("20261230")).is_empty());
    // … then go into November's pack, all at once.
    let made = a.pack_at(at("20261231"));
    assert_eq!(made.len(), 1);
    assert_eq!(
        listed(&made[0]),
        [
            "20261108", "20261108", "20261109", "20261109", "20261109", "20261110"
        ]
    );
    a.mirror(&drive).sync().unwrap();
    let mut left: Vec<String> = names(&a.data)
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left.len(), 2, "October's pack, November's pack: {left:?}");
    assert_eq!(a.ids().len(), 9, "every event still read");
    assert!(a.pack_at(at("20261231")).is_empty(), "nothing more to do");
}

#[test]
fn an_older_pack_of_several_days_waits_for_its_month() {
    let root = tmp("pold");
    let drive = drive(&root);
    let a = Dev::new(&root, "a");
    for (seq, day) in [(1, "20261201"), (2, "20261202"), (3, "20261203")] {
        a.put(day, seq);
    }
    // A pack as the former policy made it: several days in one.
    let sources: Vec<(PathBuf, Vec<u8>)> = names(&a.data)
        .into_iter()
        .map(|r| (r.clone(), fs::read(a.data.join(&r)).unwrap()))
        .collect();
    let (name, bytes) = pack::build("a", 3, &sources);
    fs::write(a.data.join("journal/a").join(&name), bytes).unwrap();
    a.mirror(&drive).sync().unwrap();
    assert_eq!(a.plain(), 0);
    a.put("20261203", 4);
    a.put("20261204", 5);
    a.put("20261204", 6);
    let made = a.pack_at(at("20261210"));
    assert_eq!(
        made.len(),
        1,
        "December 4 only: the old pack stays as it is"
    );
    assert_eq!(listed(&made[0]), ["20261204", "20261204"]);
    a.mirror(&drive).sync().unwrap();
    // Once December has been over for 30 days, it goes into one pack, the
    // old one with it.
    assert!(a.pack_at(at("20270110")).is_empty());
    let made = a.pack_at(at("20270201"));
    assert_eq!(made.len(), 1);
    assert_eq!(listed(&made[0]).len(), 6);
    a.mirror(&drive).sync().unwrap();
    assert_eq!(names(&a.data).len(), 1, "{:?}", names(&a.data));
    assert_eq!(a.ids().len(), 6);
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
    // Not copied back: the pack carries them — nor read, sync after sync,
    // for a removal the store cannot make.
    let reads = mem.reads.load(std::sync::atomic::Ordering::Relaxed);
    let r = m.sync().unwrap();
    assert!(!r.changed(), "{r:?}");
    assert_eq!(a.plain(), 0);
    assert_eq!(
        mem.reads.load(std::sync::atomic::Ordering::Relaxed),
        reads,
        "a sync with nothing new reads nothing there"
    );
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

// ---------- A month's pack is made once ----------

#[test]
fn a_months_pack_is_made_once() {
    let root = tmp("ponce");
    let drive = drive(&root);
    let a = Dev::new(&root, "a");
    let day = |n: u64| {
        (chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap() + chrono::Days::new(n))
            .format("%Y%m%d")
            .to_string()
    };
    // Two writes a day through November; a pack and a sync every day until
    // January 5.
    let mut seq = 0;
    for n in 0..66 {
        if n < 30 {
            for _ in 0..2 {
                seq += 1;
                a.put(&day(n), seq);
            }
        }
        a.pack_at(at(&day(n)));
        a.mirror(&drive).sync().unwrap();
    }
    assert_eq!(
        actions(&a.safe(), "packed").len(),
        31,
        "one pack per day, then November's — not November's again every day"
    );
    assert_eq!(names(&a.data).len(), 1, "November's pack");
    assert_eq!(names(&drive), names(&a.data));
    assert_eq!(a.ids().len(), 60);
    assert_eq!(
        a.safe().kept().len(),
        90,
        "the attic: each file and each day's pack, once"
    );
}

// ---------- A pack covers its own folder only ----------

#[test]
fn a_pack_covers_only_the_files_of_its_own_folder() {
    let root = tmp("pforeign");
    let drive = drive(&root);
    let (a, b) = (Dev::new(&root, "a"), Dev::new(&root, "b"));
    b.write(3);
    b.mirror(&drive).sync().unwrap();
    a.mirror(&drive).sync().unwrap();
    // A pack in `a`'s folder that lists `b`'s files, whole and verified.
    let sources: Vec<(PathBuf, Vec<u8>)> = names(&b.data)
        .into_iter()
        .map(|r| (r.clone(), fs::read(b.data.join(&r)).unwrap()))
        .collect();
    let (name, bytes) = pack::build("a", 3, &sources);
    let rel = PathBuf::from("journal/a").join(&name);
    put(&a.data, &rel, &bytes);
    let mut cover = Coverage::default();
    assert!(cover.add(&rel, &bytes), "verified");
    for (r, bytes) in &sources {
        assert!(!cover.listed(r, bytes.len() as u64));
        assert!(cover.holding(r, bytes).is_empty());
    }
    // It travels like any file and removes nothing, anywhere.
    for _ in 0..2 {
        let r = a.mirror(&drive).sync().unwrap();
        assert!(r.removed.is_empty() && r.removed_there.is_empty(), "{r:?}");
        let r = b.mirror(&drive).sync().unwrap();
        assert!(r.removed.is_empty() && r.removed_there.is_empty(), "{r:?}");
    }
    assert_eq!(b.plain(), 3);
    assert_eq!(
        b.journal().last_seq("b"),
        3,
        "b still numbers after its own"
    );
    assert!(b.safe().kept().is_empty() && a.safe().kept().is_empty());
    // Nor does it supersede b's own pack of the same files.
    let own = b.pack().unwrap();
    let own_rel = own.strip_prefix(&b.data).unwrap().to_path_buf();
    let own_bytes = fs::read(&own).unwrap();
    let mut cover = Coverage::default();
    cover.add(&rel, &bytes);
    cover.add(&own_rel, &own_bytes);
    assert!(cover.holding(&own_rel, &own_bytes).is_empty());
    assert!(cover.holding(&rel, &bytes).is_empty());
    assert!(!cover.holding(&sources[0].0, &sources[0].1).is_empty());
}

// ---------- A pack is checked once ----------

#[test]
fn a_pack_is_checked_once_while_it_keeps_its_length_and_time() {
    let root = tmp("pmemo");
    let a = Dev::new(&root, "a");
    a.write(3);
    let p = a.pack().unwrap();
    let good = fs::read(&p).unwrap();
    let mut bad = good.clone();
    let n = bad.len();
    bad[n - 5] ^= 0x20;
    let set_time = |t: SystemTime| {
        fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(t)
            .unwrap()
    };
    let verified = |p: &Path| matches!(pack::check_file(p).unwrap(), pack::Check::Verified(_));
    // Just written: checked every time (its time may not tell a change yet).
    assert!(verified(&p));
    fs::write(&p, &bad).unwrap();
    assert_eq!(pack::check_file(&p).unwrap(), pack::Check::Damaged);
    fs::write(&p, &good).unwrap();
    // Settled: read and hashed once, remembered by length and time.
    let then = SystemTime::now() - Duration::from_secs(600);
    set_time(then);
    assert!(verified(&p));
    fs::write(&p, &bad).unwrap();
    set_time(then);
    assert!(verified(&p), "not read again");
    // Any change of its time or length has it read again.
    set_time(then + Duration::from_secs(1));
    assert_eq!(pack::check_file(&p).unwrap(), pack::Check::Damaged);
    fs::write(&p, &good[..n - 1]).unwrap();
    set_time(then);
    assert_eq!(pack::check_file(&p).unwrap(), pack::Check::Partial);
    assert!(pack::check_file(&root.join("none.jsonl")).is_err());
}

#[test]
fn a_remembered_check_never_removes_anything() {
    let root = tmp("pmemosafe");
    let drive = drive(&root);
    let a = Dev::new(&root, "a");
    a.write(4);
    a.mirror(&drive).sync().unwrap();
    let p = a.pack().unwrap();
    let rel = p.strip_prefix(&a.data).unwrap().to_path_buf();
    // The pack is settled and checked (remembered as verified)…
    let then = SystemTime::now() - Duration::from_secs(600);
    let set_time = |t: SystemTime| {
        fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(t)
            .unwrap()
    };
    set_time(then);
    assert!(matches!(
        pack::check_file(&p).unwrap(),
        pack::Check::Verified(_)
    ));
    // … then damaged without a trace, here and (copied as it is) there.
    let mut bad = fs::read(&p).unwrap();
    let n = bad.len();
    bad[n - 5] ^= 0x20;
    fs::write(&p, &bad).unwrap();
    set_time(then);
    put(&drive, &rel, &bad);
    let r = a.mirror(&drive).sync().unwrap();
    assert!(r.removed.is_empty() && r.removed_there.is_empty(), "{r:?}");
    assert_eq!(a.plain(), 4, "a removal reads the pack again");
    assert!(a.safe().kept().is_empty());
}

// ---------- The journal's safe ----------

#[test]
fn packs_are_traced_in_the_journals_safe() {
    let root = tmp("psafe");
    let a = Dev::new(&root, "a");
    a.write(3);
    let safe = Safe::new(root.join("elsewhere"));
    let made = a
        .journal()
        .safe(safe.clone())
        .pack_at("a", &eager(), tomorrow())
        .unwrap();
    assert_eq!(made.len(), 1);
    assert_eq!(actions(&safe, "packed").len(), 1);
    assert_eq!(actions(&safe, "covered").len(), 3);
    assert!(a.safe().read_trace().is_empty(), "not beside the lock");
}
