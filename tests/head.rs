//! Heads (spec §21): few growing files on the shared side, the detail kept
//! on its device, nothing lost whatever happens.

mod common;

use common::*;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use sync_files::head::{self, HEAD_MAX, head_rel, is_head};
use sync_files::{Journal, Mirror, Own, Policy, Shared};

#[derive(serde::Deserialize)]
struct Ev {
    id: String,
}

fn line(dev: &str, seq: u32, pad: usize) -> String {
    format!(
        "{{\"id\":\"{dev}-{seq}\",\"device\":\"{dev}\",\"seq\":{seq},\"pad\":\"{}\"}}",
        "x".repeat(pad)
    )
}

fn write_ev(data: &Path, dev: &str, seq: u32) -> PathBuf {
    write_event(data, dev, seq, &line(dev, seq, 5))
}

fn ids(data: &Path) -> BTreeSet<String> {
    let read = Journal::new(data, data).read(|e: &Ev| e.id.as_str());
    read.events.into_iter().map(|e| e.id).collect()
}

fn dev(root: &Path, name: &str, drive: &Path) -> (PathBuf, Mirror) {
    let (data, m) = device(root, name, drive);
    (data, m.heads(true))
}

fn through(mem: &Arc<Mem>, root: &Path, name: &str) -> (PathBuf, Mirror) {
    let data = root.join(name);
    fs::create_dir_all(&data).unwrap();
    let m = Mirror::with_shared(mem.clone(), &data)
        .own(Own::new(name, &data, "journal.lock"))
        .heads(true);
    (data, m)
}

fn eager() -> Policy {
    Policy {
        min_age: Duration::ZERO,
        ..Default::default()
    }
}

#[test]
fn names_of_heads() {
    assert!(is_head(&head_rel("mac", 1)));
    assert_eq!(head::number(&head_rel("mac", 12345)), Some(12345));
    for no in [
        "journal/mac/head-0001~8601ec8c.jsonl",
        "journal/mac/head-0001 (1).jsonl",
        "journal/mac/head-1.jsonl",
        "journal/mac/sub/head-0001.jsonl",
        "journal/mac/pack-000001-8601ec8c.jsonl",
    ] {
        assert!(!is_head(Path::new(no)), "{no}");
    }
}

#[test]
fn many_writes_make_one_shared_file_and_keep_their_detail() {
    let root = tmp("head_many");
    let drive = drive(&root);
    let (a, ma) = dev(&root, "a", &drive);
    let (b, mb) = dev(&root, "b", &drive);
    for i in 1..=30 {
        write_ev(&a, "a", i);
        ma.sync().unwrap();
    }
    assert_eq!(names(&drive), vec![head_rel("a", 1)]);
    assert_eq!(names(&a).len(), 31, "the small files stay on their device");
    mb.sync().unwrap();
    assert_eq!(names(&b), vec![head_rel("a", 1)]);
    assert_eq!(ids(&b), ids(&a));
    // The head grows, the other device follows; then nothing moves.
    write_ev(&a, "a", 31);
    ma.sync().unwrap();
    mb.sync().unwrap();
    assert_eq!(ids(&b).len(), 31);
    assert!(!ma.sync().unwrap().changed());
    assert!(!mb.sync().unwrap().changed());
    assert_eq!(ma.compare().unwrap().only_here, 0);
}

#[test]
fn the_small_files_and_packs_already_shared_are_filed_away() {
    let root = tmp("head_migrate");
    let drive = drive(&root);
    let (a, old) = device(&root, "a", &drive);
    let (b, mb) = dev(&root, "b", &drive);
    for i in 1..=5 {
        write_ev(&a, "a", i);
    }
    old.sync().unwrap();
    mb.sync().unwrap();
    assert_eq!(names(&drive).len(), 5);
    let ma = old.heads(true);
    let r = ma.sync().unwrap();
    assert_eq!(r.removed_there.len(), 5);
    assert_eq!(names(&drive), vec![head_rel("a", 1)]);
    assert_eq!(names(&a).len(), 6);
    assert_eq!(ma.the_safe().kept().len(), 5);
    mb.sync().unwrap();
    assert_eq!(names(&b), vec![head_rel("a", 1)]);
    assert_eq!(ids(&b).len(), 5);
    // Then its own detail goes into a pack, that stays here.
    Journal::new(&a, &a).pack("a", &eager()).unwrap();
    ma.sync().unwrap();
    assert_eq!(names(&a).len(), 2, "{:?}", names(&a));
    assert_eq!(names(&drive), vec![head_rel("a", 1)]);
    assert_eq!(ids(&a).len(), 5);
}

#[test]
fn a_full_head_is_left_and_the_next_one_starts() {
    let root = tmp("head_roll");
    let drive = drive(&root);
    let (a, ma) = dev(&root, "a", &drive);
    for i in 1..=5 {
        write_event(&a, "a", i, &line("a", i, HEAD_MAX / 2));
    }
    ma.sync().unwrap();
    let shared = names(&drive);
    assert_eq!(shared.len(), 5, "{shared:?}");
    let first = fs::read(drive.join(head_rel("a", 1))).unwrap();
    write_ev(&a, "a", 6);
    let r = ma.sync().unwrap();
    assert_eq!(r.pushed, vec![head_rel("a", 5)], "only the last one again");
    assert_eq!(fs::read(drive.join(head_rel("a", 1))).unwrap(), first);
}

#[test]
fn a_reinstalled_device_continues_its_seq_and_its_head() {
    let root = tmp("head_reinstall");
    let drive = drive(&root);
    let (a, ma) = dev(&root, "a", &drive);
    let (b, mb) = dev(&root, "b", &drive);
    for i in 1..=3 {
        write_ev(&a, "a", i);
    }
    ma.sync().unwrap();
    mb.sync().unwrap();
    fs::remove_dir_all(a.join("journal")).unwrap();
    ma.pull_own().unwrap().unwrap();
    assert_eq!(Journal::new(&a, &a).last_seq("a"), 3);
    // Even one that wrote, and made a head, before seeing its former one.
    fs::remove_dir_all(a.join("journal")).unwrap();
    write_ev(&a, "a", 9);
    let other = root.join("other");
    fs::create_dir_all(&other).unwrap();
    Mirror::new(&other, &a)
        .own(Own::new("a", &a, "journal.lock"))
        .heads(true)
        .sync()
        .unwrap();
    ma.sync().unwrap();
    mb.sync().unwrap();
    assert_eq!(ids(&a).len(), 4);
    assert_eq!(ids(&b), ids(&a));
    assert_eq!(names(&drive), vec![head_rel("a", 1)]);
    assert!(mb.status().diverged.is_empty());
}

#[test]
fn a_shared_head_cut_deleted_or_overwritten_is_repaired() {
    let root = tmp("head_repair");
    let drive = drive(&root);
    let (a, ma) = dev(&root, "a", &drive);
    let (b, mb) = dev(&root, "b", &drive);
    for i in 1..=4 {
        write_ev(&a, "a", i);
    }
    ma.sync().unwrap();
    mb.sync().unwrap();
    let shared = drive.join(head_rel("a", 1));
    let whole = fs::read(&shared).unwrap();
    // Its owner is gone for good: another device repairs it.
    fs::write(&shared, &whole[..whole.len() / 2]).unwrap();
    mb.sync().unwrap();
    assert_ne!(fs::read(&shared).unwrap(), whole, "maybe being written");
    age(&shared);
    mb.sync().unwrap();
    assert_eq!(fs::read(&shared).unwrap(), whole);
    fs::remove_file(&shared).unwrap();
    mb.sync().unwrap();
    assert_eq!(fs::read(&shared).unwrap(), whole);
    // Its owner does so at once.
    fs::write(&shared, &whole[..whole.len() / 2]).unwrap();
    ma.sync().unwrap();
    assert_eq!(fs::read(&shared).unwrap(), whole);
    // Other content: nobody loses an event, and it settles.
    fs::write(&shared, b"{\"id\":\"z\"}\n").unwrap();
    mb.sync().unwrap();
    assert_eq!(ids(&b).len(), 5);
    for _ in 0..3 {
        ma.sync().unwrap();
        mb.sync().unwrap();
    }
    assert_eq!(ids(&a), ids(&b));
    assert!(!ma.sync().unwrap().changed() && !mb.sync().unwrap().changed());
}

#[test]
fn an_older_version_and_a_new_one_do_not_fight() {
    let root = tmp("head_mixed");
    let drive = drive(&root);
    let (a, old_a) = device(&root, "a", &drive);
    let (b, old_b) = device(&root, "b", &drive);
    for i in 1..=4 {
        write_ev(&a, "a", i);
        write_ev(&b, "b", i);
    }
    for _ in 0..2 {
        old_a.sync().unwrap();
        old_b.sync().unwrap();
    }
    let ma = old_a.heads(true);
    ma.sync().unwrap();
    // The older version puts the files back; they are not removed again.
    let mut moves = 0;
    for _ in 0..6 {
        moves += usize::from(old_b.sync().unwrap().changed());
        let r = ma.sync().unwrap();
        moves += r.removed_there.len();
    }
    assert!(moves <= 1, "{moves}");
    write_ev(&a, "a", 5);
    write_ev(&b, "b", 5);
    ma.sync().unwrap();
    old_b.sync().unwrap();
    ma.sync().unwrap();
    assert_eq!(ids(&a).len(), 10);
    assert_eq!(ids(&b), ids(&a));
}

/// A provider whose listing keeps the lengths it first gave.
struct Stale(
    Arc<Mem>,
    std::sync::Mutex<std::collections::BTreeMap<PathBuf, u64>>,
);

impl Shared for Stale {
    fn describe(&self) -> String {
        self.0.describe()
    }
    fn reachable(&self) -> sync_files::Result<()> {
        Ok(())
    }
    fn files(&self) -> sync_files::Result<std::collections::BTreeMap<PathBuf, u64>> {
        let mut first = self.1.lock().unwrap();
        for (k, n) in self.0.files()? {
            first.entry(k).or_insert(n);
        }
        Ok(first.clone())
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
    fn fresh(&self, _: &Path) -> bool {
        false
    }
    fn stale_lengths(&self) -> bool {
        true
    }
}

#[test]
fn a_listing_with_old_lengths_does_not_hide_new_events() {
    let root = tmp("head_stale");
    let mem = Arc::new(Mem::default());
    let (a, ma) = through(&mem, &root, "a");
    let b = root.join("b");
    let mb = Mirror::with_shared(Arc::new(Stale(mem.clone(), Default::default())), &b)
        .own(Own::new("b", &b, "journal.lock"))
        .heads(true);
    for i in 1..=5 {
        write_ev(&a, "a", i);
        write_ev(&b, "b", i);
        ma.sync().unwrap();
        mb.sync().unwrap();
        assert_eq!(ids(&b).len() as u32, 2 * i, "seen though listed as before");
    }
    ma.sync().unwrap();
    assert_eq!(ids(&a), ids(&b));
    assert_eq!(mem.names().len(), 2);
    let writes = mem.writes.load(Ordering::Relaxed);
    mb.sync().unwrap();
    assert_eq!(mem.writes.load(Ordering::Relaxed), writes, "nothing sent");
}

#[test]
fn a_sync_with_nothing_new_reads_nothing_there() {
    let root = tmp("head_idle");
    let mem = Arc::new(Mem::default());
    let (a, ma) = through(&mem, &root, "a");
    let (_, mb) = through(&mem, &root, "b");
    for i in 1..=5 {
        write_ev(&a, "a", i);
    }
    ma.sync().unwrap();
    mb.sync().unwrap();
    let reads = mem.reads.load(Ordering::Relaxed);
    ma.sync().unwrap();
    mb.sync().unwrap();
    assert_eq!(mem.reads.load(Ordering::Relaxed), reads);
}

#[test]
fn a_cloud_api_leaves_heads_out() {
    let root = tmp("head_cloud");
    let drive = drive(&root);
    let (a, ma) = dev(&root, "a", &drive);
    write_ev(&a, "a", 1);
    ma.sync().unwrap();
    let mut cloud = FakeCloud::default();
    let mut list = sync_files::RemoteList::default();
    let own = Own::new("a", &a, "journal.lock");
    sync_files::sync_remote(&a, Some(&own), &mut cloud, &mut list, true, &safe_of(&a)).unwrap();
    assert_eq!(cloud.rels().len(), 1);
    assert!(cloud.rels().iter().all(|r| !is_head(Path::new(r))));
}

// ---------- Random scenarios ----------

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Devices — the last one of an older version — write, pack, sync and are
/// reinstalled while the store fails: no event readable on a device ever
/// goes away (a reinstall aside), and all of them end everywhere.
fn run(seed: u64) {
    let mut rng = Rng::new(seed);
    let root = tmp(&format!("head_chaos_{seed}"));
    let mem = Arc::new(Mem::default());
    let mut devs: Vec<(String, PathBuf, Mirror)> = (0..4)
        .map(|i| {
            let name = format!("dev-{i}");
            let (data, m) = through(&mem, &root, &name);
            (name, data, m.heads(i < 3))
        })
        .collect();
    let mut next = [0u32; 4];
    let mut seen = vec![BTreeSet::new(); 4];
    let mut truth = BTreeSet::new();
    for step in 0..env("CHAOS_STEPS", 120) {
        let i = rng.below(devs.len());
        let (name, data, m) = &mut devs[i];
        match rng.below(100) {
            0..35 => {
                next[i] += 1;
                write_ev(data, name, next[i]);
                truth.insert(format!("{name}-{}", next[i]));
            }
            35..68 => drop(m.sync()),
            68..72 => drop(m.pull()),
            72..78 => {
                Journal::new(&*data, &*data).pack(name, &eager()).unwrap();
            }
            78..81 => mem.faults().offline ^= true,
            81..84 => mem.faults().fail_writes += 1,
            84..87 => mem.faults().cut_writes += 1,
            87..89 => mem.faults().fresh ^= true,
            89..93 => {
                let files = mem.names();
                if !files.is_empty() {
                    let rel = &files[rng.below(files.len())];
                    let b = mem.get(rel).unwrap();
                    mem.set(rel, &b[..rng.below(b.len() + 1)]);
                }
            }
            93..97 => {
                let files = mem.names();
                if !files.is_empty() {
                    let rel = files[rng.below(files.len())].clone();
                    mem.files.lock().unwrap().remove(&rel);
                }
            }
            97 => {
                // Reinstalled once everything it wrote is on another device.
                let others: BTreeSet<_> = (0..4)
                    .filter(|j| *j != i)
                    .flat_map(|j| seen[j].clone())
                    .collect();
                if seen[i].is_subset(&others) && ids(data).is_subset(&others) {
                    fs::remove_dir_all(&*data).unwrap();
                    fs::create_dir_all(&*data).unwrap();
                    seen[i].clear();
                }
            }
            _ => {}
        }
        for (j, (n, data, _)) in devs.iter().enumerate() {
            let now = ids(data);
            assert!(
                seen[j].is_subset(&now),
                "seed {seed}, step {step}: {n} lost {:?}",
                seen[j].difference(&now).collect::<Vec<_>>()
            );
            seen[j] = now;
        }
    }
    *mem.faults() = Faults::default();
    for _ in 0..5 {
        for (n, _, m) in &devs {
            m.sync().unwrap_or_else(|e| panic!("seed {seed}: {n}: {e}"));
        }
    }
    for (n, data, m) in &devs {
        assert_eq!(ids(data), truth, "seed {seed}: {n} did not converge");
        assert!(
            !m.sync().unwrap().changed(),
            "seed {seed}: {n} still moving"
        );
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn chaos_with_heads() {
    if let Some(s) = std::env::var("CHAOS_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        return run(s);
    }
    let seeds: Vec<u64> = (0..env("CHAOS_SEEDS", 6)).collect();
    for chunk in seeds.chunks(8) {
        std::thread::scope(|s| {
            for &seed in chunk {
                s.spawn(move || run(seed));
            }
        });
    }
}
