//! Random scenarios, seeded and reproducible: devices write and sync while
//! the shared side misbehaves (copies cut short, files deleted by a person,
//! the folder gone, the store offline, writes refused…). At every step:
//!
//! - nothing is corrupted: every copy anywhere is a prefix of what its
//!   writer wrote (a sync never mixes contents, never invents a kept copy
//!   when nothing diverged);
//! - nothing shrinks or vanishes here: a device's files only grow.
//!
//! Then, once healthy, a few syncs of every device must converge: every
//! side holds every file, whole, and one more sync does nothing.
//!
//! More: `CHAOS_SEEDS=500 CHAOS_STEPS=400 cargo test --release --test chaos`
//! (`just chaos`). A failure names its seed and step: replay it with
//! `CHAOS_SEED=<seed>`.

mod common;

use common::*;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use sync_files::{Mirror, Own, RemoteList, sync_remote};

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// The seeds to run: `CHAOS_SEED` alone, else `0..CHAOS_SEEDS`.
fn seeds(default: u64) -> Vec<u64> {
    match std::env::var("CHAOS_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        Some(one) => vec![one],
        None => (0..env("CHAOS_SEEDS", default)).collect(),
    }
}

/// Run `run` for every seed, several at once (each in its own folders).
fn run_seeds(default: u64, run: fn(u64)) {
    let seeds = seeds(default);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    for chunk in seeds.chunks(threads) {
        std::thread::scope(|s| {
            for &seed in chunk {
                s.spawn(move || run(seed));
            }
        });
    }
}

fn steps() -> usize {
    env("CHAOS_STEPS", 100) as usize
}

type Truth = BTreeMap<PathBuf, Vec<u8>>;

struct Dev {
    name: String,
    data: PathBuf,
    seq: u32,
    /// Sizes last seen here: they may only grow.
    seen: BTreeMap<PathBuf, u64>,
}

impl Dev {
    fn new(root: &Path, i: usize) -> Self {
        let name = format!("dev-{i}");
        let data = root.join(&name);
        Self {
            name,
            data,
            seq: 0,
            seen: BTreeMap::new(),
        }
    }

    /// A new journal file, as the app writes one.
    fn write(&mut self, rng: &mut Rng, truth: &mut Truth) {
        self.seq += 1;
        let pad = "x".repeat(rng.below(60));
        let body = format!(
            "{{\"dev\":\"{}\",\"seq\":{},\"pad\":\"{pad}\"}}",
            self.name, self.seq
        );
        let rel = write_event(&self.data, &self.name, self.seq, &body);
        truth.insert(rel, format!("{body}\n").into_bytes());
    }

    /// The invariants of this device's copy.
    fn check(&mut self, truth: &Truth, at: &str) {
        let now = contents(&self.data);
        for (rel, bytes) in &now {
            let want = truth.get(rel).unwrap_or_else(|| {
                panic!(
                    "{at}: {} has {} that nobody wrote",
                    self.name,
                    rel.display()
                )
            });
            assert!(
                want.starts_with(bytes),
                "{at}: {} holds a corrupt {}",
                self.name,
                rel.display()
            );
        }
        for (rel, n) in &self.seen {
            let m = now.get(rel).map(|b| b.len() as u64);
            assert!(
                m.is_some_and(|m| m >= *n),
                "{at}: {} lost or shrank {} ({n} → {m:?})",
                self.name,
                rel.display()
            );
        }
        self.seen = now.into_iter().map(|(k, v)| (k, v.len() as u64)).collect();
    }
}

/// A shared side holds only prefixes of what was written (no kept copy: nothing diverges here).
fn check_shared(files: &BTreeMap<PathBuf, Vec<u8>>, truth: &Truth, at: &str) {
    for (rel, bytes) in files {
        let want = truth.get(rel).unwrap_or_else(|| {
            panic!(
                "{at}: the shared side has {} that nobody wrote",
                rel.display()
            )
        });
        assert!(
            want.starts_with(bytes),
            "{at}: the shared side holds a corrupt {}",
            rel.display()
        );
    }
}

fn converged<'a>(devs: impl IntoIterator<Item = &'a Dev>, truth: &Truth, seed: u64) {
    for d in devs {
        assert_eq!(
            contents(&d.data),
            *truth,
            "seed {seed}: {} did not converge",
            d.name
        );
    }
}

fn pick<'a, T>(rng: &mut Rng, v: &'a [T]) -> Option<&'a T> {
    (!v.is_empty()).then(|| &v[rng.below(v.len())])
}

// ---------- Through a folder of the file system ----------

fn folder_mirror(drive: &Path, d: &Dev) -> Mirror {
    Mirror::new(drive, &d.data).own(Own::new(&d.name, &d.data, "journal.lock"))
}

fn folder_run(seed: u64) {
    let mut rng = Rng::new(seed);
    let root = tmp(&format!("chaos_fs_{seed}"));
    let drive = drive(&root);
    let parked = root.join("drive.unmounted");
    let mut devs: Vec<Dev> = (0..3).map(|i| Dev::new(&root, i)).collect();
    let mut truth = Truth::new();
    for step in 0..steps() {
        let at = format!("seed {seed}, step {step}");
        let i = rng.below(devs.len());
        match rng.below(100) {
            0..35 => devs[i].write(&mut rng, &mut truth),
            35..65 => {
                folder_mirror(&drive, &devs[i])
                    .sync()
                    .unwrap_or_else(|e| panic!("{at}: {e}"));
            }
            65..72 => {
                folder_mirror(&drive, &devs[i])
                    .pull()
                    .unwrap_or_else(|e| panic!("{at}: {e}"));
            }
            72..84 => {
                // The sync app wrote only part of a file (old, or still being written).
                let files = names(&drive);
                if let Some(rel) = pick(&mut rng, &files) {
                    let p = drive.join(rel);
                    let bytes = fs::read(&p).unwrap();
                    if bytes.len() > 1 {
                        fs::write(&p, &bytes[..1 + rng.below(bytes.len() - 1)]).unwrap();
                        if rng.chance(50) {
                            age(&p);
                        }
                    }
                }
            }
            84..90 => {
                // A person deleted a file of the shared folder.
                if let Some(rel) = pick(&mut rng, &names(&drive)) {
                    fs::remove_file(drive.join(rel)).unwrap();
                }
            }
            90..92 => {
                let _ = fs::remove_dir_all(drive.join("journal"));
            }
            92..96 => {
                // The sync app is not running: an error, the folder never made.
                fs::rename(&drive, &parked).unwrap();
                assert!(folder_mirror(&drive, &devs[i]).sync().is_err(), "{at}");
                assert!(!drive.exists(), "{at}: the shared folder was created");
                fs::rename(&parked, &drive).unwrap();
            }
            _ => {
                if devs.len() < 5 {
                    devs.push(Dev::new(&root, devs.len()));
                }
            }
        }
        for d in &mut devs {
            d.check(&truth, &at);
        }
        check_shared(&contents(&drive), &truth, &at);
    }
    // Healthy again: nothing is being written any more.
    for _ in 0..3 {
        for d in &devs {
            for rel in names(&drive) {
                age(&drive.join(rel));
            }
            folder_mirror(&drive, d).sync().unwrap();
        }
    }
    converged(&devs, &truth, seed);
    assert_eq!(
        contents(&drive),
        truth,
        "seed {seed}: the folder did not converge"
    );
    for d in &devs {
        assert!(
            !folder_mirror(&drive, d).sync().unwrap().changed(),
            "seed {seed}: still moving"
        );
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn chaos_through_a_folder() {
    run_seeds(2, folder_run);
}

// ---------- Through a store without paths, with faults ----------

fn store_run(seed: u64) {
    let mut rng = Rng::new(seed);
    let root = tmp(&format!("chaos_mem_{seed}"));
    let mem = Arc::new(Mem::default());
    let mut devs: Vec<Dev> = (0..3).map(|i| Dev::new(&root, i)).collect();
    let mirror = |d: &Dev| {
        Mirror::with_shared(mem.clone(), &d.data).own(Own::new(&d.name, &d.data, "journal.lock"))
    };
    let mut truth = Truth::new();
    for step in 0..steps() {
        let at = format!("seed {seed}, step {step}");
        let i = rng.below(devs.len());
        match rng.below(100) {
            0..35 => devs[i].write(&mut rng, &mut truth),
            // Errors are expected here: the faults below.
            35..65 => drop(mirror(&devs[i]).sync()),
            65..70 => drop(mirror(&devs[i]).pull()),
            70..73 => drop(mirror(&devs[i]).pull_own()),
            73..78 => mem.faults().offline ^= true,
            78..81 => mem.faults().unreachable ^= true,
            81..85 => mem.faults().fail_writes += 1 + rng.below(2),
            85..89 => mem.faults().cut_writes += 1,
            89..92 => mem.faults().fresh ^= true,
            92..96 => {
                if let Some(rel) = pick(&mut rng, &mem.names()) {
                    let bytes = mem.get(rel).unwrap();
                    if bytes.len() > 1 {
                        mem.set(rel, &bytes[..1 + rng.below(bytes.len() - 1)]);
                    }
                }
            }
            96..99 => {
                if let Some(rel) = pick(&mut rng, &mem.names()) {
                    mem.files.lock().unwrap().remove(rel);
                }
            }
            _ => {
                if devs.len() < 5 {
                    devs.push(Dev::new(&root, devs.len()));
                }
            }
        }
        for d in &mut devs {
            d.check(&truth, &at);
        }
        check_shared(&mem.files.lock().unwrap().clone(), &truth, &at);
    }
    *mem.faults() = Faults::default();
    for _ in 0..3 {
        for d in &devs {
            mirror(d)
                .sync()
                .unwrap_or_else(|e| panic!("seed {seed}: healthy sync failed: {e}"));
        }
    }
    converged(&devs, &truth, seed);
    assert_eq!(
        *mem.files.lock().unwrap(),
        truth,
        "seed {seed}: the store did not converge"
    );
    for d in &devs {
        assert!(
            !mirror(d).sync().unwrap().changed(),
            "seed {seed}: still moving"
        );
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn chaos_through_a_store_with_faults() {
    run_seeds(4, store_run);
}

// ---------- Through a cloud API ----------

fn cloud_run(seed: u64) {
    let mut rng = Rng::new(seed);
    let root = tmp(&format!("chaos_cloud_{seed}"));
    let mut cloud = FakeCloud::default();
    let mut devs: Vec<(Dev, RemoteList)> = (0..3)
        .map(|i| (Dev::new(&root, i), RemoteList::default()))
        .collect();
    let mut truth = Truth::new();
    for step in 0..steps() {
        let at = format!("seed {seed}, step {step}");
        let i = rng.below(devs.len());
        match rng.below(100) {
            0..35 => devs[i].0.write(&mut rng, &mut truth),
            35..70 => {
                let push = rng.chance(85);
                let (d, list) = &mut devs[i];
                let own = Own::new(&d.name, &d.data, "journal.lock");
                // Errors are expected here: the faults below.
                let _ = sync_remote(
                    &d.data,
                    Some(&own),
                    &mut cloud,
                    list,
                    push,
                    &safe_of(&d.data),
                );
            }
            70..75 => cloud.faults.offline ^= true,
            75..80 => cloud.faults.fail_writes += 1 + rng.below(3),
            80..84 => cloud.changes_fail ^= true,
            84..90 => {
                // A person emptied the trash of a file.
                let rels: Vec<String> = cloud.rels().into_iter().collect();
                if let Some(rel) = pick(&mut rng, &rels) {
                    cloud.remove(rel);
                }
            }
            90..94 => devs[i].1 = RemoteList::default(),
            94..97 => devs[i].1.full_at = None,
            _ => {
                if devs.len() < 5 {
                    devs.push((Dev::new(&root, devs.len()), RemoteList::default()));
                }
            }
        }
        for (d, _) in &mut devs {
            d.check(&truth, &at);
            // Remote copies are whole: nothing here is ever a part of a file.
            for (rel, bytes) in contents(&d.data) {
                assert_eq!(
                    truth[&rel],
                    bytes,
                    "{at}: {} holds part of {}",
                    d.name,
                    rel.display()
                );
            }
        }
        for (f, bytes) in &cloud.files {
            if !cloud.gone.contains(&f.id) {
                assert_eq!(
                    truth.get(Path::new(&f.rel)),
                    Some(bytes),
                    "{at}: the cloud holds a wrong {}",
                    f.rel
                );
            }
        }
    }
    cloud.faults = Faults::default();
    cloud.changes_fail = false;
    for _ in 0..2 {
        for (d, list) in &mut devs {
            sync_remote(&d.data, None, &mut cloud, list, true, &safe_of(&d.data))
                .unwrap_or_else(|e| panic!("seed {seed}: healthy sync failed: {e}"));
        }
    }
    converged(devs.iter().map(|(d, _)| d), &truth, seed);
    let want: std::collections::BTreeSet<String> = truth
        .keys()
        .map(|p| sync_files::files::rel_text(p))
        .collect();
    assert_eq!(
        cloud.rels(),
        want,
        "seed {seed}: the cloud did not converge"
    );
    let reads = cloud.reads;
    for (d, list) in &mut devs {
        assert!(
            !sync_remote(&d.data, None, &mut cloud, list, true, &safe_of(&d.data))
                .unwrap()
                .changed(),
            "seed {seed}: still moving"
        );
    }
    assert_eq!(
        cloud.reads, reads,
        "seed {seed}: an idle sync read something"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn chaos_through_a_cloud() {
    run_seeds(6, cloud_run);
}
