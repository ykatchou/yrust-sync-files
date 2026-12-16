//! The sync of a data folder with a shared side (§6, §7, §9, §16): through a
//! folder of the file system, and through any `Shared` store (an Android
//! document tree), faults included.

mod common;

use common::*;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};
use sync_files::{
    Compare, DirLock, Error, Journal, Mirror, Own, Policy, Report, Safe, Shared, beside,
};

// ---------- Meeting and converging ----------

#[test]
fn two_devices_meet_through_the_folder() {
    let root = tmp("meet");
    let drive = drive(&root);
    let (a, ma) = device(&root, "mac-aaaa", &drive);
    let (b, mb) = device(&root, "phone-bbbb", &drive);
    write_event(&a, "mac-aaaa", 1, "{\"from\":\"mac\"}");
    write_event(&b, "phone-bbbb", 1, "{\"from\":\"phone\"}");
    assert_eq!(ma.sync().unwrap().pushed.len(), 1);
    let r = mb.sync().unwrap();
    assert_eq!((r.pulled.len(), r.pushed.len()), (1, 1));
    assert_eq!(ma.sync().unwrap().pulled.len(), 1);
    assert_eq!(contents(&a), contents(&b));
    assert_eq!(contents(&a), contents(&drive));
    assert!(
        !ma.sync().unwrap().changed() && !mb.sync().unwrap().changed(),
        "twice in a row: nothing more"
    );
    assert_eq!(ma.compare().unwrap(), Compare::default());
    let s = ma.status();
    assert!(s.error.is_none() && s.last_sync.is_some());
    assert_eq!(s.folder, drive.display().to_string());
}

#[test]
fn many_devices_converge_whatever_the_order() {
    let root = tmp("many");
    let drive = drive(&root);
    let names_: Vec<String> = (0..5).map(|i| format!("dev-{i}")).collect();
    let devices: Vec<(PathBuf, Mirror)> = names_.iter().map(|n| device(&root, n, &drive)).collect();
    for (i, (data, _)) in devices.iter().enumerate() {
        for seq in 1..=3 {
            write_event(
                data,
                &names_[i],
                seq,
                &format!("{{\"dev\":{i},\"seq\":{seq}}}"),
            );
        }
    }
    // Backwards then forwards: every file reaches every device.
    for (_, m) in devices.iter().rev().chain(devices.iter()) {
        m.sync().unwrap();
    }
    let want = contents(&devices[0].0);
    assert_eq!(want.len(), 15);
    for (data, _) in &devices {
        assert_eq!(contents(data), want);
    }
    assert_eq!(contents(&drive), want);
}

#[test]
fn a_sync_with_nothing_new_writes_and_reads_nothing() {
    let root = tmp("idle");
    let mem = Arc::new(Mem::default());
    let a = root.join("a");
    let m = Mirror::with_shared(mem.clone(), &a);
    write_event(&a, "mac", 1, "{}");
    write_event(&a, "mac", 2, "{}");
    m.sync().unwrap();
    let (w, r) = (
        mem.writes.load(std::sync::atomic::Ordering::Relaxed),
        mem.reads.load(std::sync::atomic::Ordering::Relaxed),
    );
    for _ in 0..3 {
        assert_eq!(m.sync().unwrap(), Report::default());
    }
    assert_eq!(mem.writes.load(std::sync::atomic::Ordering::Relaxed), w);
    assert_eq!(mem.reads.load(std::sync::atomic::Ordering::Relaxed), r);
}

#[test]
fn deep_folders_large_files_and_any_names_are_copied() {
    let root = tmp("shapes");
    let drive = drive(&root);
    let (a, ma) = device(&root, "téléphone-ñ", &drive);
    let (b, mb) = device(&root, "mac", &drive);
    put(
        &a,
        Path::new("journal/téléphone-ñ/2026/12/x y.jsonl"),
        b"{\"deep\":true}\n",
    );
    let big: Vec<u8> = (0..3_000_000u32)
        .map(|i| b"0123456789abcdef\n"[(i % 17) as usize])
        .collect();
    put(&a, Path::new("journal/téléphone-ñ/big.jsonl"), &big);
    ma.sync().unwrap();
    mb.sync().unwrap();
    assert_eq!(contents(&b), contents(&a));
    assert_eq!(
        fs::read(b.join("journal/téléphone-ñ/big.jsonl")).unwrap(),
        big
    );
}

// ---------- The shared folder missing ----------

#[test]
fn a_missing_folder_is_reported_never_created_and_caught_up() {
    let root = tmp("gone");
    let drive = root.join("drive");
    let (a, m) = device(&root, "mac-aaaa", &drive);
    write_event(&a, "mac-aaaa", 1, "{}");
    let e = m.sync().unwrap_err();
    assert!(e.contains("not found"), "{e}");
    assert_eq!(m.status().error.as_deref(), Some(e.as_str()), "recorded");
    assert!(m.reachable().is_err());
    assert!(m.compare().is_err());
    assert!(!drive.exists(), "never created by a sync");
    assert!(m.pull().is_err() && !drive.exists());
    fs::create_dir_all(&drive).unwrap();
    assert_eq!(m.sync().unwrap().pushed.len(), 1);
    assert!(m.status().error.is_none());
}

#[test]
fn a_file_where_the_folder_should_be_is_missing_too() {
    let root = tmp("isfile");
    let drive = root.join("drive");
    fs::write(&drive, b"not a folder").unwrap();
    let (a, m) = device(&root, "mac", &drive);
    write_event(&a, "mac", 1, "{}");
    assert!(m.sync().unwrap_err().contains("not found"));
    assert_eq!(fs::read(&drive).unwrap(), b"not a folder");
}

#[test]
fn messages_are_the_apps() {
    let root = tmp("msg");
    let (_, m) = device(&root, "mac-aaaa", &root.join("none"));
    let m = m.messages(|e| match e {
        Error::Missing(_) => "dossier introuvable".into(),
        other => format!("autre : {other}"),
    });
    assert_eq!(m.sync().unwrap_err(), "dossier introuvable");
    assert_eq!(m.status().error.as_deref(), Some("dossier introuvable"));
    assert_eq!(m.reachable().unwrap_err(), "dossier introuvable");
    assert_eq!(m.pull().unwrap_err(), "dossier introuvable");
}

// ---------- Nothing is ever deleted ----------

#[test]
fn the_folder_is_repaired_from_any_replica() {
    let root = tmp("repair");
    let drive = drive(&root);
    let (a, ma) = device(&root, "mac-aaaa", &drive);
    let (_, mb) = device(&root, "phone-bbbb", &drive);
    write_event(&a, "mac-aaaa", 1, "{}");
    ma.sync().unwrap();
    mb.sync().unwrap();
    fs::remove_dir_all(drive.join("journal")).unwrap();
    assert_eq!(mb.sync().unwrap().pushed.len(), 1, "B puts A's file back");
    assert_eq!(contents(&drive), contents(&a));
}

#[test]
fn a_file_lost_here_comes_back() {
    let root = tmp("lost");
    let drive = drive(&root);
    let (a, m) = device(&root, "mac", &drive);
    let rel = write_event(&a, "mac", 1, "{}");
    write_event(&a, "mac", 2, "{}");
    m.sync().unwrap();
    fs::remove_file(a.join(&rel)).unwrap();
    assert_eq!(m.sync().unwrap().pulled, vec![rel.clone()]);
    assert!(a.join(&rel).exists());
    assert!(drive.join(&rel).exists(), "and nothing was deleted there");
}

#[test]
fn ignored_files_stay_where_they_are() {
    let root = tmp("ignored");
    let drive = drive(&root);
    let (a, m) = device(&root, "mac", &drive);
    for rel in [
        "journal/mac/.hidden.jsonl",
        "journal/mac/notes.txt",
        "other/x.jsonl",
        "x.jsonl",
        "journal/mac/.x.jsonl.1-2-3.tmp",
    ] {
        put(&a, Path::new(rel), b"x\n");
        put(&drive, Path::new(&rel.replace("mac", "phone")), b"y\n");
    }
    put(&a, Path::new("journal/mac/empty.jsonl"), b"");
    assert_eq!(m.sync().unwrap(), Report::default());
    assert!(!drive.join("journal/mac").exists());
    assert!(!a.join("journal/phone").exists());
}

#[test]
fn a_placeholder_is_copied_once_it_has_content() {
    // A sync app first shows an empty file, then fills it.
    let root = tmp("placeholder");
    let drive = drive(&root);
    let (a, m) = device(&root, "mac", &drive);
    let rel = rel_of("phone", 1);
    put(&drive, &rel, b"");
    assert!(!m.sync().unwrap().changed());
    assert!(!a.join(&rel).exists());
    put(&drive, &rel, b"{}\n");
    assert_eq!(m.sync().unwrap().pulled, vec![rel]);
}

// ---------- Never shrink, keep both contents ----------

fn padded(a: &Path) -> (PathBuf, Vec<u8>) {
    let rel = write_event(
        a,
        "mac-aaaa",
        1,
        "{\"event\":1,\"pad\":\"xxxxxxxxxxxxxxxx\"}",
    );
    let full = fs::read(a.join(&rel)).unwrap();
    (rel, full)
}

#[test]
fn an_old_shorter_copy_there_is_completed() {
    let root = tmp("shorter");
    let drive = drive(&root);
    let (a, m) = device(&root, "mac-aaaa", &drive);
    let (rel, full) = padded(&a);
    m.sync().unwrap();
    fs::write(drive.join(&rel), &full[..10]).unwrap();
    age(&drive.join(&rel));
    assert_eq!(m.sync().unwrap().pushed, vec![rel.clone()]);
    assert_eq!(fs::read(drive.join(&rel)).unwrap(), full);
}

#[test]
fn a_fresh_shorter_copy_there_is_left_for_later() {
    let root = tmp("fresh");
    let drive = drive(&root);
    let (a, m) = device(&root, "mac-aaaa", &drive);
    let (rel, full) = padded(&a);
    m.sync().unwrap();
    fs::write(drive.join(&rel), &full[..10]).unwrap();
    let r = m.sync().unwrap();
    assert_eq!((r.waiting, r.changed()), (1, false));
    assert_eq!(
        fs::read(drive.join(&rel)).unwrap(),
        &full[..10],
        "being written: not touched"
    );
    assert_eq!(fs::read(a.join(&rel)).unwrap(), full, "ours never shrinks");
    age(&drive.join(&rel));
    assert_eq!(m.sync().unwrap().pushed, vec![rel]);
}

#[test]
fn a_longer_copy_there_wins_here() {
    let root = tmp("longer");
    let drive = drive(&root);
    let (a, m) = device(&root, "mac-aaaa", &drive);
    let (rel, full) = padded(&a);
    m.sync().unwrap();
    let longer = [full.as_slice(), b"{\"event\":2}\n"].concat();
    fs::write(drive.join(&rel), &longer).unwrap();
    assert_eq!(m.sync().unwrap().pulled, vec![rel.clone()]);
    assert_eq!(fs::read(a.join(&rel)).unwrap(), longer);
}

#[test]
fn two_contents_under_one_name_are_both_kept_on_both_sides() {
    let root = tmp("diverge");
    let drive = drive(&root);
    let (a, m) = device(&root, "mac-aaaa", &drive);
    let (rel, full) = padded(&a);
    m.sync().unwrap();
    let other = b"{\"other\":true}\n".to_vec();
    fs::write(drive.join(&rel), &other).unwrap();
    let r = m.sync().unwrap();
    assert_eq!(r.diverged, vec![rel.clone()]);
    assert_eq!(fs::read(a.join(&rel)).unwrap(), full, "ours untouched");
    assert_eq!(
        fs::read(drive.join(&rel)).unwrap(),
        other,
        "theirs untouched"
    );
    assert_eq!(
        fs::read(a.join(beside(&rel, &other))).unwrap(),
        other,
        "theirs kept here"
    );
    assert_eq!(
        fs::read(drive.join(beside(&rel, &full))).unwrap(),
        full,
        "ours kept there"
    );
    assert_eq!(m.status().diverged, vec![rel.display().to_string()]);
    m.sync().unwrap();
    assert_eq!(names(&a).len(), 3, "the two kept copies cross over");
    assert_eq!(names(&a), names(&drive));
    // Stable: still reported, nothing more made.
    for _ in 0..3 {
        assert_eq!(m.sync().unwrap().diverged, vec![rel.clone()]);
    }
    assert_eq!(names(&a).len(), 3);
}

#[test]
fn three_contents_under_one_name_end_on_every_side() {
    let root = tmp("three");
    let drive = drive(&root);
    let devices: Vec<(PathBuf, Mirror)> = ["a", "b", "c"]
        .iter()
        .map(|n| device(&root, n, &drive))
        .collect();
    let rel = rel_of("shared-name", 1);
    // Three lengths: a sync compares lengths first (see `same_length_is_taken_as_the_same_file`).
    let version = |i: usize| format!("{{\"version\":\"{}\"}}\n", "v".repeat(i + 1));
    for (i, (data, _)) in devices.iter().enumerate() {
        put(data, &rel, version(i).as_bytes());
    }
    for _ in 0..3 {
        for (_, m) in &devices {
            m.sync().unwrap();
        }
    }
    let want = names(&drive);
    assert_eq!(
        want.len(),
        4,
        "the name and the three contents kept: {want:?}"
    );
    for (i, (data, _)) in devices.iter().enumerate() {
        assert_eq!(names(data), want);
        assert_eq!(
            fs::read(data.join(&rel)).unwrap(),
            version(i).as_bytes(),
            "each keeps its own"
        );
    }
    for (_, m) in &devices {
        assert!(!m.sync().unwrap().changed(), "converged");
    }
}

/// Journal files are immutable, so a sync compares lengths: two different
/// contents of the same length are not seen (the spec's assumption, §6).
/// Change this test if the comparison gets stronger.
#[test]
fn same_length_is_taken_as_the_same_file() {
    let root = tmp("samelen");
    let drive = drive(&root);
    let (a, m) = device(&root, "mac", &drive);
    let rel = rel_of("mac", 1);
    put(&a, &rel, b"{\"a\":1}\n");
    put(&drive, &rel, b"{\"b\":2}\n");
    assert_eq!(m.sync().unwrap(), Report::default());
}

// ---------- Pulling only ----------

#[test]
fn pull_brings_files_in_and_sends_none() {
    let root = tmp("pull");
    let drive = drive(&root);
    let (a, m) = device(&root, "mac", &drive);
    write_event(&a, "mac", 1, "{}");
    let theirs = rel_of("phone", 1);
    put(&drive, &theirs, b"{}\n");
    let (rel, full) = (rel_of("mac", 2), b"{\"long\":\"enough\"}\n".to_vec());
    put(&a, &rel, &full);
    put(&drive, &rel, &full[..5]);
    age(&drive.join(&rel));
    let r = m.pull().unwrap();
    assert_eq!((r.pulled, r.pushed), (vec![theirs], vec![]));
    assert!(!drive.join(rel_of("mac", 1)).exists());
    assert_eq!(
        fs::read(drive.join(&rel)).unwrap(),
        &full[..5],
        "not completed by a pull"
    );
    assert!(m.status().last_sync.is_some());
}

#[test]
fn own_files_come_back_first_under_the_journal_lock() {
    let root = tmp("own");
    let drive = drive(&root);
    let (a, m) = device(&root, "mac-aaaa", &drive);
    write_event(&a, "mac-aaaa", 1, "{}");
    let (b, mb) = device(&root, "phone-bbbb", &drive);
    write_event(&b, "phone-bbbb", 1, "{}");
    m.sync().unwrap();
    mb.sync().unwrap();
    // A reinstall: same device id, empty data folder; only its own files.
    fs::remove_dir_all(a.join("journal")).unwrap();
    fs::remove_file(a.join("sync.json")).unwrap();
    let r = m.pull_own().unwrap().unwrap();
    assert_eq!(r.pulled.len(), 1);
    assert!(r.pulled[0].starts_with("journal/mac-aaaa"));
    assert!(
        a.join("journal.lock").exists(),
        "written under the journal lock"
    );
    assert!(!a.join("sync.json").exists(), "no status recorded");
    // Held by another sync of this device: a try-sync and pull_own skip.
    let held = DirLock::exclusive(&a, "sync.lock").unwrap();
    assert!(m.try_sync().is_none());
    assert!(m.pull_own().is_none());
    drop(held);
    assert_eq!(
        m.try_sync().unwrap().unwrap().pulled.len(),
        1,
        "then the other devices'"
    );
}

#[test]
fn pull_own_needs_an_own_folder() {
    let root = tmp("noown");
    let drive = drive(&root);
    let m = Mirror::new(&drive, root.join("a"));
    assert!(m.pull_own().is_none());
    let unnamed = Mirror::new(&drive, root.join("b")).own(Own::from_file(
        root.join("no-device"),
        &root,
        "j.lock",
    ));
    assert!(unnamed.pull_own().is_none(), "no device id yet");
}

#[test]
fn pull_own_on_a_missing_folder_is_an_error() {
    let root = tmp("ownmissing");
    let (_, m) = device(&root, "mac", &root.join("none"));
    assert!(m.pull_own().unwrap().is_err());
}

#[test]
fn own_files_wait_for_the_apps_writer_and_others_do_not() {
    let root = tmp("ownwait");
    let drive = drive(&root);
    let (a, m) = device(&root, "mac", &drive);
    put(&drive, &rel_of("phone", 1), b"{}\n");
    let writer = DirLock::exclusive(&a, "journal.lock").unwrap();
    assert_eq!(
        m.sync().unwrap().pulled.len(),
        1,
        "another device's file: no wait"
    );
    put(&drive, &rel_of("mac", 1), b"{}\n");
    let (tx, rx) = mpsc::channel();
    let m2 = m.clone();
    std::thread::spawn(move || tx.send(m2.sync()).unwrap());
    assert!(
        rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "waits for the writer"
    );
    drop(writer);
    let r = rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
    assert_eq!(r.pulled, vec![rel_of("mac", 1)]);
}

#[test]
fn own_device_read_from_a_file() {
    let root = tmp("devfile");
    let own = Own::from_file(root.join("device"), &root, "journal.lock");
    assert_eq!(own.device(), None);
    assert_eq!(own.folder(), None);
    fs::write(root.join("device"), " mac-cccc\n").unwrap();
    assert_eq!(
        own.device().as_deref(),
        Some("mac-cccc"),
        "read when needed, trimmed"
    );
    assert_eq!(own.folder(), Some(PathBuf::from("journal/mac-cccc")));
    assert!(
        own.guard(Path::new("journal/mac-cccc/x.jsonl"))
            .unwrap()
            .is_some()
    );
    assert!(
        own.guard(Path::new("journal/mac-cccc-2/x.jsonl"))
            .unwrap()
            .is_none(),
        "by folder, not by prefix"
    );
    assert!(
        own.guard(Path::new("journal/other/x.jsonl"))
            .unwrap()
            .is_none()
    );
    fs::write(root.join("device"), "  \n").unwrap();
    assert_eq!(own.device(), None);
}

// ---------- Status and state ----------

#[test]
fn state_elsewhere_than_the_data_folder() {
    let root = tmp("state");
    let drive = drive(&root);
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
    assert_eq!(m.data(), a.as_path());
}

#[test]
fn the_status_belongs_to_one_folder() {
    let root = tmp("statusfolder");
    let (d1, d2) = (drive(&root), root.join("drive2"));
    fs::create_dir_all(&d2).unwrap();
    let (a, m1) = device(&root, "mac", &d1);
    write_event(&a, "mac", 1, "{}");
    m1.sync().unwrap();
    let m2 = Mirror::new(&d2, &a);
    assert_eq!(
        m2.status(),
        Default::default(),
        "another folder: no status yet"
    );
    m2.sync().unwrap();
    assert_eq!(m2.status().folder, d2.display().to_string());
    assert_eq!(
        m1.status(),
        Default::default(),
        "the status file now speaks of the other folder"
    );
}

#[test]
fn counts_last_until_something_moves_and_errors_keep_the_last_sync() {
    let root = tmp("counts");
    let drive = drive(&root);
    let (a, m) = device(&root, "mac", &drive);
    write_event(&a, "mac", 1, "{}");
    write_event(&a, "mac", 2, "{}");
    m.sync().unwrap();
    let first = m.status();
    assert_eq!((first.pushed, first.pulled), (2, 0));
    m.sync().unwrap();
    let second = m.status();
    assert_eq!(second.pushed, 2, "an idle sync keeps the last counts");
    assert!(second.last_sync >= first.last_sync);
    m.record_error("boom");
    let s = m.status();
    assert_eq!(
        (s.error.as_deref(), s.last_sync),
        (Some("boom"), second.last_sync)
    );
    m.sync().unwrap();
    assert!(m.status().error.is_none());
}

#[test]
fn a_broken_status_file_is_replaced() {
    let root = tmp("badstatus");
    let drive = drive(&root);
    let (a, m) = device(&root, "mac", &drive);
    fs::write(a.join("sync.json"), b"{not json").unwrap();
    assert_eq!(m.status(), Default::default());
    m.sync().unwrap();
    assert!(m.status().last_sync.is_some());
}

#[test]
fn compare_counts_without_copying() {
    let root = tmp("compare");
    let drive = drive(&root);
    let (a, m) = device(&root, "mac", &drive);
    write_event(&a, "mac", 1, "{}");
    write_event(&a, "mac", 2, "{}");
    put(&drive, &rel_of("phone", 1), b"{}\n");
    let both = rel_of("mac", 3);
    put(&a, &both, b"{\"x\":1}\n");
    put(&drive, &both, b"{}\n");
    assert_eq!(
        m.compare().unwrap(),
        Compare {
            only_here: 2,
            only_there: 1,
            differ: 1
        }
    );
    assert_eq!(names(&a).len(), 3, "nothing copied");
}

#[test]
fn reports_add_up() {
    let mut r = Report {
        pulled: vec!["a".into()],
        waiting: 1,
        ..Default::default()
    };
    assert!(r.changed());
    r.merge(Report {
        pushed: vec!["b".into()],
        diverged: vec!["c".into()],
        waiting: 2,
        ..Default::default()
    });
    assert_eq!(r.pulled.len() + r.pushed.len() + r.diverged.len(), 3);
    assert_eq!(r.waiting, 3);
    assert!(
        !Report {
            waiting: 5,
            diverged: vec!["x".into()],
            ..Default::default()
        }
        .changed()
    );
}

#[test]
fn a_new_device_without_a_data_folder() {
    let root = tmp("newdev");
    let drive = drive(&root);
    put(&drive, &rel_of("mac", 1), b"{}\n");
    let data = root.join("not/made/yet");
    let m = Mirror::new(&drive, &data).state_dir(root.join("local"));
    assert_eq!(m.sync().unwrap().pulled.len(), 1);
    assert!(data.join(rel_of("mac", 1)).exists());
}

// ---------- Several syncs at once ----------

#[test]
fn syncs_of_one_device_take_turns() {
    let root = tmp("turns");
    let drive = drive(&root);
    let (a, m) = device(&root, "mac", &drive);
    put(&drive, &rel_of("phone", 1), b"{}\n");
    let writer = {
        let a = a.clone();
        std::thread::spawn(move || {
            for seq in 1..=30 {
                write_event(&a, "mac", seq, "{}");
            }
        })
    };
    let syncs: Vec<_> = (0..4)
        .map(|_| {
            let m = m.clone();
            std::thread::spawn(move || {
                for _ in 0..10 {
                    m.sync().unwrap();
                }
            })
        })
        .collect();
    writer.join().unwrap();
    for s in syncs {
        s.join().unwrap();
    }
    m.sync().unwrap();
    assert_eq!(contents(&a), contents(&drive));
    assert_eq!(names(&a).len(), 31);
    assert!(
        all_files(&drive).iter().all(|p| !p
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with('.')),
        "no temp file left"
    );
}

#[test]
fn devices_syncing_at_once_converge() {
    let root = tmp("atonce");
    let drive = drive(&root);
    let devices: Vec<(String, PathBuf, Mirror)> = (0..4)
        .map(|i| {
            let n = format!("dev-{i}");
            let (d, m) = device(&root, &n, &drive);
            (n, d, m)
        })
        .collect();
    let handles: Vec<_> = devices
        .iter()
        .map(|(n, d, m)| {
            let (n, d, m) = (n.clone(), d.clone(), m.clone());
            std::thread::spawn(move || {
                for seq in 1..=8 {
                    write_event(&d, &n, seq, &format!("{{\"seq\":{seq}}}"));
                    m.sync().unwrap();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    for _ in 0..2 {
        for (_, _, m) in &devices {
            m.sync().unwrap();
        }
    }
    let want = contents(&drive);
    assert_eq!(want.len(), 32);
    for (_, d, _) in &devices {
        assert_eq!(contents(d), want);
    }
}

// ---------- Through a store without paths, with faults ----------

#[test]
fn a_store_other_than_a_folder_syncs_the_same() {
    let root = tmp("store");
    let mem = Arc::new(Mem::default());
    let (a, b) = (root.join("a"), root.join("b"));
    let (ma, mb) = (
        Mirror::with_shared(mem.clone(), &a),
        Mirror::with_shared(mem.clone(), &b),
    );
    write_event(&a, "mac-aaaa", 1, "{}");
    write_event(&b, "phone-bbbb", 1, "{}");
    ma.sync().unwrap();
    mb.sync().unwrap();
    ma.sync().unwrap();
    assert_eq!(contents(&a), contents(&b));
    assert_eq!(names(&a).len(), 2);
    assert_eq!(mem.names(), names(&a));
    assert_eq!(ma.folder, PathBuf::from("mem://drive/app"));
    assert_eq!(ma.compare().unwrap(), Compare::default());
}

#[test]
fn an_unreachable_store_changes_nothing() {
    let root = tmp("unreach");
    let mem = Arc::new(Mem::default());
    mem.set(&rel_of("phone", 1), b"{}\n");
    let a = root.join("a");
    let m = Mirror::with_shared(mem.clone(), &a);
    write_event(&a, "mac", 1, "{}");
    mem.faults().unreachable = true;
    let e = m.sync().unwrap_err();
    assert!(e.contains("mem://drive/app"), "{e}");
    assert_eq!(names(&a).len(), 1);
    assert_eq!(mem.names().len(), 1);
    mem.faults().unreachable = false;
    assert!(m.sync().unwrap().changed());
}

#[test]
fn an_offline_store_is_an_error_then_catches_up() {
    let root = tmp("offline");
    let mem = Arc::new(Mem::default());
    let a = root.join("a");
    let m = Mirror::with_shared(mem.clone(), &a);
    write_event(&a, "mac", 1, "{}");
    mem.faults().offline = true;
    assert_eq!(m.sync().unwrap_err(), "offline");
    assert!(m.compare().is_err());
    mem.faults().offline = false;
    assert_eq!(m.sync().unwrap().pushed.len(), 1);
}

#[test]
fn a_failed_write_is_retried_by_the_next_sync() {
    let root = tmp("failwrite");
    let mem = Arc::new(Mem::default());
    let a = root.join("a");
    let m = Mirror::with_shared(mem.clone(), &a);
    for seq in 1..=3 {
        write_event(&a, "mac", seq, "{}");
    }
    mem.faults().fail_writes = 2;
    assert!(m.sync().is_err());
    assert!(m.status().error.is_some());
    assert_eq!(
        mem.names().len(),
        1,
        "the two refused files are skipped, the third still travels"
    );
    let r = m.sync().unwrap();
    assert_eq!(r.pushed.len(), 2);
    assert!(m.status().error.is_none());
    assert_eq!(mem.names(), names(&a));
}

#[test]
fn a_copy_cut_short_there_is_completed_next_time() {
    let root = tmp("cut");
    let mem = Arc::new(Mem::default());
    let a = root.join("a");
    let m = Mirror::with_shared(mem.clone(), &a);
    let rel = write_event(&a, "mac", 1, "{\"some\":\"content\"}");
    let full = fs::read(a.join(&rel)).unwrap();
    mem.faults().cut_writes = 1;
    assert!(m.sync().is_err());
    assert_eq!(mem.get(&rel).unwrap(), &full[..full.len() / 2]);
    assert_eq!(m.sync().unwrap().pushed, vec![rel.clone()]);
    assert_eq!(mem.get(&rel).unwrap(), full);
    // A device that read the half copy meanwhile completes it too.
    let b = root.join("b");
    put(&b, &rel, &full[..full.len() / 2]);
    let mb = Mirror::with_shared(mem.clone(), &b);
    assert_eq!(mb.sync().unwrap().pulled, vec![rel.clone()]);
    assert_eq!(fs::read(b.join(&rel)).unwrap(), full);
}

#[test]
fn a_store_still_writing_is_waited_for() {
    let root = tmp("memfresh");
    let mem = Arc::new(Mem::default());
    let a = root.join("a");
    let m = Mirror::with_shared(mem.clone(), &a);
    let rel = write_event(&a, "mac", 1, "{\"some\":\"content\"}");
    let full = fs::read(a.join(&rel)).unwrap();
    mem.set(&rel, &full[..4]);
    mem.faults().fresh = true;
    assert_eq!(m.sync().unwrap().waiting, 1);
    assert_eq!(mem.get(&rel).unwrap(), &full[..4]);
    mem.faults().fresh = false;
    assert_eq!(m.sync().unwrap().pushed, vec![rel.clone()]);
    assert_eq!(mem.get(&rel).unwrap(), full);
}

// ---------- What a sync did is traced, whatever happens next ----------

/// A shared store that watches the journal lock while it is read, and can
/// refuse to read one file.
struct Probe {
    mem: Arc<Mem>,
    lock_dir: PathBuf,
    held_during_read: AtomicBool,
    fail_read: Option<PathBuf>,
}

impl Probe {
    fn new(mem: &Arc<Mem>, lock_dir: &Path, fail_read: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            mem: mem.clone(),
            lock_dir: lock_dir.to_path_buf(),
            held_during_read: AtomicBool::new(false),
            fail_read,
        })
    }
}

impl Shared for Probe {
    fn describe(&self) -> String {
        self.mem.describe()
    }
    fn reachable(&self) -> sync_files::Result<()> {
        self.mem.reachable()
    }
    fn files(&self) -> sync_files::Result<BTreeMap<PathBuf, u64>> {
        self.mem.files()
    }
    fn read(&self, rel: &Path) -> sync_files::Result<Vec<u8>> {
        if DirLock::try_exclusive(&self.lock_dir, "journal.lock")
            .unwrap()
            .is_none()
        {
            self.held_during_read.store(true, Ordering::Relaxed);
        }
        if self.fail_read.as_deref() == Some(rel) {
            return Err("read refused".into());
        }
        self.mem.read(rel)
    }
    fn write(&self, rel: &Path, bytes: &[u8]) -> sync_files::Result<()> {
        self.mem.write(rel, bytes)
    }
    fn exists(&self, rel: &Path) -> bool {
        self.mem.exists(rel)
    }
    fn fresh(&self, rel: &Path) -> bool {
        self.mem.fresh(rel)
    }
    fn can_remove(&self) -> bool {
        true
    }
    fn remove(&self, rel: &Path) -> sync_files::Result<()> {
        self.mem.remove(rel)
    }
}

fn traced(safe: &Safe, action: &str) -> usize {
    safe.read_trace()
        .iter()
        .filter(|t| t.action == action)
        .count()
}

#[test]
fn a_file_pulled_by_a_sync_that_then_fails_is_traced() {
    let root = tmp("failtrace");
    let mem = Arc::new(Mem::default());
    let b = root.join("b");
    let m = Mirror::with_shared(mem.clone(), &b).own(Own::new("b", &b, "journal.lock"));
    // `a`'s file waits there and sorts before the one of `b` to push.
    let theirs = rel_of("a", 1);
    mem.set(&theirs, b"{\"from\":\"a\"}\n");
    write_event(&b, "b", 1, "{\"from\":\"b\"}");
    mem.faults().fail_writes = 1;
    assert!(m.sync().is_err());
    assert!(b.join(&theirs).exists(), "the pull really happened");
    let trace = m.the_safe().read_trace();
    let pulled: Vec<&str> = trace
        .iter()
        .filter(|t| t.action == "pulled")
        .map(|t| t.file.as_str())
        .collect();
    assert_eq!(pulled, vec![theirs.to_str().unwrap()]);
    let s = m.status();
    assert!(s.error.is_some() && s.last_sync.is_none());
    assert_eq!((s.pulled, s.pushed), (0, 0));
}

#[test]
fn pull_own_traces_what_it_pulled() {
    let root = tmp("pullowntrace");
    let mem = Arc::new(Mem::default());
    let a = root.join("a");
    let m = Mirror::with_shared(mem.clone(), &a).own(Own::new("a", &a, "journal.lock"));
    let rel = rel_of("a", 1);
    mem.set(&rel, b"{\"from\":\"a\"}\n");
    let r = m.pull_own().unwrap().unwrap();
    assert_eq!(r.pulled, vec![rel.clone()]);
    let trace = m.the_safe().read_trace();
    assert_eq!(trace.len(), 1);
    assert_eq!(trace[0].action, "pulled");
    assert_eq!(trace[0].file, rel.to_str().unwrap());
    assert!(m.status().last_sync.is_none(), "still no status");
}

#[test]
fn the_journal_lock_is_free_while_the_shared_side_is_read() {
    let root = tmp("lockfree");
    let mem = Arc::new(Mem::default());
    let a = root.join("a");
    fs::create_dir_all(&a).unwrap();
    let rel = rel_of("a", 1);
    mem.set(&rel, b"{\"from\":\"a\"}\n");
    let probe = Probe::new(&mem, &a, None);
    let m = Mirror::with_shared(probe.clone(), &a).own(Own::new("a", &a, "journal.lock"));
    assert_eq!(m.sync().unwrap().pulled, vec![rel.clone()]);
    assert!(a.join(&rel).exists());
    assert!(
        !probe.held_during_read.load(Ordering::Relaxed),
        "the app's writes never wait for the shared side"
    );
}

#[test]
fn a_removal_done_before_a_failure_is_traced() {
    let root = tmp("removetrace");
    let mem = Arc::new(Mem::default());
    let (data, local) = (root.join("a"), root.join("a.local"));
    fs::create_dir_all(&data).unwrap();
    let journal = Journal::new(&data, &local);
    for _ in 0..4 {
        journal
            .append("a", 1, |seq, _| {
                Ok((
                    format!("{{\"id\":\"e-a-{seq}\",\"device\":\"a\",\"seq\":{seq}}}\n"),
                    (),
                ))
            })
            .unwrap();
    }
    let mirror = |shared: Arc<dyn Shared>| {
        Mirror::with_shared(shared, &data)
            .state_dir(&local)
            .own(journal.own("a"))
    };
    mirror(mem.clone()).sync().unwrap();
    let covered = names(&data);
    assert!(covered.len() >= 3, "{covered:?}");
    let eager = Policy {
        min_age: Duration::ZERO,
        ..Policy::default()
    };
    let packed = journal
        .pack_at("a", &eager, SystemTime::now() + Duration::from_secs(86_400))
        .unwrap();
    assert_eq!(packed.len(), 1);
    // Not the first covered file in path order.
    let broken = covered[1].clone();
    let probe = Probe::new(&mem, &local, Some(broken));
    let m = mirror(probe);
    assert!(m.sync().is_err());
    let gone_here = covered.iter().filter(|p| !data.join(p).exists()).count();
    let gone_there = covered.iter().filter(|p| !mem.exists(p)).count();
    assert!(gone_here >= 1 && gone_there >= 1);
    let safe = m.the_safe();
    assert_eq!(traced(&safe, "removed"), gone_here);
    assert_eq!(traced(&safe, "removed_there"), gone_there);
}

// ---------- A file that fails does not keep the others from travelling ----------

#[test]
fn one_file_that_cannot_be_read_does_not_stop_the_others() {
    let root = tmp("onebad");
    let mem = Arc::new(Mem::default());
    let b = root.join("b");
    // Two files of `a` wait there — the first one cannot be read — and `b`
    // has one to push, which sorts after both.
    let (bad, good) = (rel_of("a", 1), rel_of("a", 2));
    mem.set(&bad, b"{\"n\":1}\n");
    mem.set(&good, b"{\"n\":2}\n");
    let mine = write_event(&b, "b", 1, "{\"from\":\"b\"}");
    let probe = Probe::new(&mem, &b, Some(bad.clone()));
    let m = Mirror::with_shared(probe, &b).own(Own::new("b", &b, "journal.lock"));
    assert_eq!(m.sync().unwrap_err(), "read refused");
    assert!(!b.join(&bad).exists());
    assert!(b.join(&good).exists(), "the next file was still pulled");
    assert!(mem.exists(&mine), "and ours still pushed");
    let s = m.status();
    assert_eq!(s.error.as_deref(), Some("read refused"));
    assert!(s.last_sync.is_none(), "a sync that skipped a file failed");
    assert_eq!(traced(&m.the_safe(), "pulled"), 1);
    assert_eq!(traced(&m.the_safe(), "pushed"), 1);
    // Once the file reads again, the next sync brings it.
    let m = Mirror::with_shared(mem.clone(), &b).own(Own::new("b", &b, "journal.lock"));
    assert_eq!(m.sync().unwrap().pulled, vec![bad.clone()]);
    assert!(m.status().error.is_none());
    assert_eq!(mem.names(), names(&b));
}

#[test]
fn three_failures_in_a_row_stop_the_sync() {
    let root = tmp("threebad");
    let mem = Arc::new(Mem::default());
    let a = root.join("a");
    let m = Mirror::with_shared(mem.clone(), &a);
    for seq in 1..=6 {
        write_event(&a, "mac", seq, "{}");
    }
    mem.faults().fail_writes = 100;
    assert_eq!(m.sync().unwrap_err(), "write refused");
    assert_eq!(
        mem.faults().fail_writes,
        97,
        "the store is likely gone: the other files are not even tried"
    );
    // A failure here and there never adds up to three in a row.
    mem.faults().fail_writes = 0;
    assert_eq!(m.sync().unwrap().pushed.len(), 6);
}

#[test]
fn a_bad_pack_there_does_not_stop_the_files() {
    let root = tmp("badpack");
    let mem = Arc::new(Mem::default());
    let b = root.join("b");
    let pack = PathBuf::from("journal/a/pack-000002-0badc0de.jsonl");
    mem.set(&pack, b"whatever");
    let file = rel_of("a", 3);
    mem.set(&file, b"{}\n");
    let probe = Probe::new(&mem, &b, Some(pack.clone()));
    let m = Mirror::with_shared(probe, &b);
    assert_eq!(m.sync().unwrap_err(), "read refused");
    assert_eq!(names(&b), vec![file], "read once, skipped, the rest pulled");
}

#[test]
fn a_lock_that_cannot_be_taken_is_said_in_the_status() {
    // The lock failing (a platform without file locks, a folder in its
    // place) stops every sync: the status says so, not a silent stop.
    let root = tmp("lockfail");
    let d = drive(&root);
    let (data, m) = device(&root, "a", &d);
    fs::create_dir_all(data.join("sync.lock")).unwrap();
    assert!(m.sync().is_err());
    assert!(m.status().error.is_some(), "recorded: {:?}", m.status());
    fs::remove_dir(data.join("sync.lock")).unwrap();
    m.sync().unwrap();
    assert_eq!(m.status().error, None, "a good sync clears it");
}
