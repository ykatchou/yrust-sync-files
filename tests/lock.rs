//! One writer at a time per device (§7).

mod common;

use common::tmp;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;
use sync_files::DirLock;

#[test]
fn try_exclusive_sees_a_holder_and_its_release() {
    let d = tmp("lock");
    let held = DirLock::exclusive(&d, "x.lock").unwrap();
    assert!(DirLock::try_exclusive(&d, "x.lock").unwrap().is_none());
    assert!(
        DirLock::try_exclusive(&d, "other.lock").unwrap().is_some(),
        "another name is another lock"
    );
    drop(held);
    let again = DirLock::try_exclusive(&d, "x.lock").unwrap();
    assert!(again.is_some(), "released on drop");
}

#[test]
fn the_lock_folder_is_made() {
    let d = tmp("lockdir").join("a/b");
    let _l = DirLock::exclusive(&d, "x.lock").unwrap();
    assert!(d.join("x.lock").is_file());
}

#[test]
fn the_lock_file_is_never_truncated() {
    // An app may keep something in its lock file (ykanban writes nothing, but
    // the lock must not clobber it either way).
    let d = tmp("locktrunc");
    std::fs::write(d.join("x.lock"), b"keep").unwrap();
    drop(DirLock::exclusive(&d, "x.lock").unwrap());
    assert_eq!(std::fs::read(d.join("x.lock")).unwrap(), b"keep");
}

#[test]
fn threads_take_turns() {
    let d = tmp("lockthreads");
    let inside = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let start = Arc::new(Barrier::new(6));
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let (d, inside, most, start) = (d.clone(), inside.clone(), most.clone(), start.clone());
            std::thread::spawn(move || {
                start.wait();
                for _ in 0..5 {
                    let _l = DirLock::exclusive(&d, "x.lock").unwrap();
                    let n = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(n, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(2));
                    inside.fetch_sub(1, Ordering::SeqCst);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(most.load(Ordering::SeqCst), 1, "never two holders at once");
}

#[test]
fn a_lock_that_cannot_be_made_is_an_error() {
    let d = tmp("lockerr");
    std::fs::write(d.join("file"), b"x").unwrap();
    assert!(DirLock::exclusive(&d.join("file"), "x.lock").is_err());
    assert!(DirLock::try_exclusive(&d.join("file"), "x.lock").is_err());
}
