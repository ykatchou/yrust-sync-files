//! Heads (spec §21): one compressed file per month and device on the shared
//! side, the detail kept on its device, nothing lost whatever happens.

mod common;

use common::*;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use sync_files::head::{self, compress, expand, head_rel, is_head, next_month, shared_rel};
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

/// The head of the month of the test files (`rel_of`), and the next one.
const NOW: u32 = 202_612;
const NEXT: u32 = 202_701;

/// What a device alone in the folder has there.
fn shared_of(dev: &str) -> Vec<PathBuf> {
    [NOW, NEXT].map(|m| shared_rel(&head_rel(dev, m))).to_vec()
}

fn there(drive: &Path) -> Vec<PathBuf> {
    sync_files::files::shared_files(drive).into_keys().collect()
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
    let h = head_rel("mac", NOW);
    assert_eq!(h, Path::new("journal/mac/head-202612.jsonl"));
    assert_eq!(head::month(&h), Some(NOW));
    assert_eq!(head::of_shared(&shared_rel(&h)), Some(h));
    assert_eq!((next_month(202_611), next_month(NOW)), (NOW, NEXT));
    for no in [
        "journal/mac/head-202612~8601ec8c.jsonl",
        "journal/mac/head-202612 (1).jsonl",
        "journal/mac/head-0001.jsonl",
        "journal/mac/head-202613.jsonl",
        "journal/mac/sub/head-202612.jsonl",
        "journal/mac/pack-000001-8601ec8c.jsonl",
    ] {
        assert!(!is_head(Path::new(no)), "{no}");
        assert!(
            head::of_shared(&shared_rel(Path::new(no))).is_none(),
            "{no}"
        );
    }
}

#[test]
fn compressed_heads_are_whole_or_said_not_to_be() {
    let text: Vec<u8> = (0..500)
        .flat_map(|i| format!("{}\n", line("a", i, 9)).into_bytes())
        .collect();
    let z = compress(&text, 0).unwrap();
    assert!(z.len() * 3 < text.len());
    assert_eq!(expand(&z), (text.clone(), true));
    assert_eq!(expand(&compress(b"", 0).unwrap()), (vec![], true));
    // Never the length of the content it replaces.
    let longer = compress(&text, z.len() as u64).unwrap();
    assert!(longer.len() > z.len());
    assert_eq!(expand(&longer), (text.clone(), true));
    // Nor that of a text a little shorter or longer.
    let lengths: BTreeSet<usize> = (0..300)
        .map(|n| compress(&text[..text.len() - n], 0).unwrap().len())
        .collect();
    assert_eq!(lengths.len(), 300);
    // Cut in the padding, it is whole all the same.
    let data = z.iter().rposition(|b| *b != 0).unwrap() + 1;
    for cut in [0, 1, 20, data / 2, data - 1] {
        let (part, whole) = expand(&z[..cut]);
        assert!(!whole && text.starts_with(&part), "{cut}");
    }
    for at in (0..z.len()).step_by(7) {
        let mut bad = z.clone();
        bad[at] ^= 4;
        let (part, whole) = expand(&bad);
        assert!(!whole || part == text, "byte {at}");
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
    assert_eq!(there(&drive), shared_of("a"));
    assert_eq!(names(&a).len(), 31, "the small files stay on their device");
    mb.sync().unwrap();
    assert_eq!(names(&b), vec![head_rel("a", NOW)]);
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
    assert_eq!(there(&drive), shared_of("a"));
    assert_eq!(names(&a).len(), 6);
    assert_eq!(ma.the_safe().kept().len(), 5);
    mb.sync().unwrap();
    assert_eq!(names(&b), vec![head_rel("a", NOW)]);
    assert_eq!(ids(&b).len(), 5);
    // Then its own detail goes into a pack, that stays here.
    Journal::new(&a, &a).pack("a", &eager()).unwrap();
    ma.sync().unwrap();
    assert_eq!(names(&a).len(), 2, "{:?}", names(&a));
    assert_eq!(there(&drive), shared_of("a"));
    assert_eq!(ids(&a).len(), 5);
}

#[test]
fn each_month_has_its_head_and_the_next_one_is_there_before() {
    let root = tmp("head_months");
    let drive = drive(&root);
    let (a, ma) = dev(&root, "a", &drive);
    let (b, mb) = dev(&root, "b", &drive);
    let put_ev = |day: &str, seq: u32| {
        let rel = PathBuf::from(format!("journal/a/{day}T120000000Z-{seq:06}.jsonl"));
        put(&a, &rel, format!("{}\n", line("a", seq, 5)).as_bytes());
    };
    put_ev("20261130", 1);
    put_ev("20261201", 2);
    ma.sync().unwrap();
    let months = [202_611, NOW, NEXT].map(|m| shared_rel(&head_rel("a", m)));
    assert_eq!(there(&drive), months);
    mb.sync().unwrap();
    let november = fs::read(drive.join(&months[0])).unwrap();
    // January: a file every device knows already.
    put_ev("20270102", 3);
    let r = ma.sync().unwrap();
    assert_eq!(r.pushed, vec![head_rel("a", NEXT)]);
    assert_eq!(mb.sync().unwrap().pulled, vec![head_rel("a", NEXT)]);
    assert_eq!(ids(&b).len(), 3);
    assert_eq!(fs::read(drive.join(&months[0])).unwrap(), november);
    assert_eq!(there(&drive).len(), 4, "and February's");
    assert!(!ma.sync().unwrap().changed() && !mb.sync().unwrap().changed());
    assert_eq!(mb.compare().unwrap(), Default::default());
}

#[test]
fn the_numbered_heads_of_0_2_go_into_the_months() {
    let root = tmp("head_v02");
    let drive = drive(&root);
    let (a, ma) = dev(&root, "a", &drive);
    let (b, mb) = dev(&root, "b", &drive);
    let mut all = Vec::new();
    for i in 1..=4 {
        write_ev(&a, "a", i);
        all.extend(format!("{}\n", line("a", i, 5)).into_bytes());
    }
    for side in [&a, &b, &drive] {
        put(side, Path::new("journal/a/head-0001.jsonl"), &all);
    }
    ma.sync().unwrap();
    mb.sync().unwrap();
    ma.sync().unwrap();
    assert_eq!(there(&drive), shared_of("a"));
    assert_eq!(names(&b), vec![head_rel("a", NOW)]);
    assert_eq!(names(&a).len(), 5, "the detail and the month");
    assert_eq!((ids(&a).len(), ids(&b).len()), (4, 4));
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
    assert_eq!(there(&drive), shared_of("a"));
    assert!(mb.status().diverged.is_empty());
}

#[test]
fn a_shared_head_cut_damaged_deleted_or_overwritten_is_repaired() {
    let root = tmp("head_repair");
    let drive = drive(&root);
    let (a, ma) = dev(&root, "a", &drive);
    let (b, mb) = dev(&root, "b", &drive);
    for i in 1..=40 {
        write_ev(&a, "a", i);
    }
    ma.sync().unwrap();
    mb.sync().unwrap();
    let shared = drive.join(shared_rel(&head_rel("a", NOW)));
    let whole = fs::read(&shared).unwrap();
    let text = expand(&whole).0;
    let good = || expand(&fs::read(&shared).unwrap()) == (text.clone(), true);
    let mut flipped = whole.clone();
    // In the data: padding follows it.
    let data = whole.iter().rposition(|b| *b != 0).unwrap() + 1;
    flipped[data / 2] ^= 4;
    flipped.push(0); // another length: seen
    for bad in [&whole[..data / 2], &flipped] {
        // Its owner is gone for good: another device repairs it.
        fs::write(&shared, bad).unwrap();
        mb.sync().unwrap();
        assert!(!good(), "maybe being written");
        age(&shared);
        mb.sync().unwrap();
        assert!(good());
        // Its owner does so at once.
        fs::write(&shared, bad).unwrap();
        ma.sync().unwrap();
        assert!(good());
        assert_eq!((ids(&a).len(), ids(&b).len()), (40, 40));
    }
    fs::remove_file(&shared).unwrap();
    mb.sync().unwrap();
    assert!(good());
    // A new device meets a damaged head: nothing taken from it, then all.
    fs::write(&shared, &flipped).unwrap();
    let (c, mc) = dev(&root, "c", &drive);
    assert_eq!(mc.sync().unwrap().waiting, 1);
    assert_eq!(ids(&c).len(), 0);
    ma.sync().unwrap();
    mc.sync().unwrap();
    assert_eq!(ids(&c).len(), 40);
    // Other content: nobody loses an event, and it settles.
    fs::write(&shared, compress(b"{\"id\":\"z\"}\n", 0).unwrap()).unwrap();
    mb.sync().unwrap();
    assert_eq!(ids(&b).len(), 41);
    for _ in 0..3 {
        ma.sync().unwrap();
        mb.sync().unwrap();
    }
    assert_eq!(ids(&a), ids(&b));
    assert!(!ma.sync().unwrap().changed() && !mb.sync().unwrap().changed());
}

#[test]
fn a_device_without_heads_and_one_with_do_not_fight() {
    let root = tmp("head_mixed");
    let drive = drive(&root);
    let (a, plain_a) = device(&root, "a", &drive);
    let (b, mb) = device(&root, "b", &drive);
    for i in 1..=4 {
        write_ev(&a, "a", i);
        write_ev(&b, "b", i);
    }
    for _ in 0..2 {
        plain_a.sync().unwrap();
        mb.sync().unwrap();
    }
    let ma = plain_a.heads(true);
    ma.sync().unwrap();
    // The other puts the files back; they are not removed again.
    let mut moves = 0;
    for _ in 0..6 {
        moves += usize::from(mb.sync().unwrap().pushed.len() > 1);
        moves += ma.sync().unwrap().removed_there.len();
    }
    assert!(moves <= 1, "{moves}");
    write_ev(&a, "a", 5);
    write_ev(&b, "b", 5);
    ma.sync().unwrap();
    mb.sync().unwrap();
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
    assert_eq!(mem.names().len(), 4, "two heads each");
    let writes = mem.writes.load(Ordering::Relaxed);
    mb.sync().unwrap();
    assert_eq!(mem.writes.load(Ordering::Relaxed), writes, "nothing sent");
}

#[test]
fn a_listing_that_hides_a_new_head_is_said() {
    let root = tmp("head_hidden");
    let mem = Arc::new(Mem::default());
    let (a, ma) = through(&mem, &root, "a");
    let b = root.join("b");
    let mb = Mirror::with_shared(Arc::new(Stale(mem.clone(), Default::default())), &b)
        .own(Own::new("b", &b, "journal.lock"))
        .heads(true);
    write_ev(&a, "a", 1);
    ma.sync().unwrap();
    assert!(mb.sync().unwrap().hidden.is_empty());
    let next = shared_rel(&head_rel("a", NEXT));
    let kept = mem.files.lock().unwrap().remove(&next).unwrap();
    let mb = Mirror::with_shared(Arc::new(Stale(mem.clone(), Default::default())), &b)
        .own(Own::new("b", &b, "journal.lock"))
        .heads(true);
    assert_eq!(mb.sync().unwrap().hidden, vec![head_rel("a", NEXT)]);
    assert_eq!(mb.status().hidden.len(), 1);
    mem.set(&next, &kept);
    mb.sync().unwrap();
    assert!(mb.status().hidden.is_empty());
}

/// A provider still listing a device's small files, from before its first
/// head: nothing known of it says that something is missing.
#[test]
fn a_listing_from_before_the_first_head_is_said() {
    let root = tmp("head_hidden_first");
    let mem = Arc::new(Mem::default());
    let at = |days: u64| chrono::Utc::now() - chrono::Days::new(days);
    let small = |dev: &str, days| sync_files::journal::batch_rel(dev, at(days), 1);
    let (new, old) = (small("mac", 3), small("retired", 90));
    mem.set(&new, format!("{}\n", line("mac", 1, 5)).as_bytes());
    mem.set(&old, format!("{}\n", line("retired", 1, 5)).as_bytes());
    let b = root.join("b");
    let phone = |heads| {
        Mirror::with_shared(Arc::new(Stale(mem.clone(), Default::default())), &b)
            .own(Own::new("b", &b, "journal.lock"))
            .heads(heads)
    };
    assert!(phone(false).sync().unwrap().hidden.is_empty());
    let month = at(3).format("%Y%m").to_string().parse().unwrap();
    let head = head_rel("mac", month);
    let r = phone(true).sync().unwrap();
    assert_eq!(r.hidden, vec![head.clone()], "not the retired one");
    assert_eq!(ids(&b).len(), 2, "what is listed is taken all the same");
    // The provider catches up.
    for h in [head.clone(), head_rel("mac", next_month(month))] {
        mem.set(&shared_rel(&h), &compress(b"", 0).unwrap());
    }
    assert!(phone(true).sync().unwrap().hidden.is_empty());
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
    // The files the older version puts back go once per device.
    for _ in 0..10 {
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
