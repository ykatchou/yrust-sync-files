//! The file primitives (spec §3, §6, §8): listing, crash-safe writes, the
//! kept-copy name and its hash.

mod common;

use common::*;
use std::fs;
use std::path::{Path, PathBuf};
use sync_files::files::{self, FRESH, JOURNAL_DIR, fresh, own_root, read, rel_text, write};
use sync_files::{Error, beside, journal_files, short_hash, write_atomic, write_atomic_in};

#[test]
fn fnv1a_test_vectors() {
    // FNV-1a 64 (low 32 bits): the same in every implementation.
    assert_eq!(short_hash(b""), "84222325");
    assert_eq!(short_hash(b"a"), "8601ec8c");
    assert_eq!(short_hash(b"foobar"), "f73967e8");
    assert_eq!(short_hash(b"{\"other\":true}\n").len(), 8);
    assert_ne!(short_hash(b"ab"), short_hash(b"ba"));
}

#[test]
fn kept_copy_names() {
    assert_eq!(
        beside(Path::new("journal/d/x-000001.jsonl"), b"a"),
        PathBuf::from("journal/d/x-000001~8601ec8c.jsonl")
    );
    assert_eq!(
        beside(Path::new("/abs/journal/d/x.jsonl"), b"a"),
        PathBuf::from("/abs/journal/d/x~8601ec8c.jsonl")
    );
    // A kept copy of a kept copy stays a .jsonl in the same folder.
    let twice = beside(&beside(Path::new("journal/d/x.jsonl"), b"a"), b"b");
    assert_eq!(twice.parent(), Some(Path::new("journal/d")));
    assert!(twice.extension().is_some_and(|e| e == "jsonl"));
    assert_ne!(
        beside(Path::new("x.jsonl"), b"a"),
        beside(Path::new("x.jsonl"), b"b")
    );
}

#[test]
fn journal_files_lists_jsonl_under_journal_sorted() {
    let root = tmp("list");
    put(&root, Path::new("journal/b/2.jsonl"), b"x\n");
    put(&root, Path::new("journal/a/1.jsonl"), b"x\n");
    put(&root, Path::new("journal/a/deep/3.jsonl"), b"x\n");
    put(&root, Path::new("journal/a/notes.txt"), b"x\n");
    put(&root, Path::new("other/4.jsonl"), b"x\n");
    put(&root, Path::new("5.jsonl"), b"x\n");
    let found: Vec<PathBuf> = journal_files(&root)
        .into_iter()
        .map(|p| p.strip_prefix(&root).unwrap().to_path_buf())
        .collect();
    assert_eq!(
        found,
        vec![
            PathBuf::from("journal/a/1.jsonl"),
            "journal/a/deep/3.jsonl".into(),
            "journal/b/2.jsonl".into()
        ]
    );
    assert!(journal_files(&root.join("none")).is_empty());
    assert_eq!(JOURNAL_DIR, "journal");
}

#[test]
fn files_skip_hidden_and_empty_and_can_be_limited() {
    let root = tmp("files");
    put(&root, Path::new("journal/a/1.jsonl"), b"one\n");
    put(
        &root,
        Path::new("journal/a/.1.jsonl.123-abc.tmp.jsonl"),
        b"temp\n",
    );
    put(&root, Path::new("journal/a/.hidden.jsonl"), b"h\n");
    put(&root, Path::new("journal/a/empty.jsonl"), b"");
    put(&root, Path::new("journal/b/2.jsonl"), b"two!\n");
    let all = files::files(&root, None);
    assert_eq!(all.len(), 2);
    assert_eq!(all[Path::new("journal/a/1.jsonl")], 4);
    assert_eq!(all[Path::new("journal/b/2.jsonl")], 5);
    let only = files::files(&root, Some(Path::new("journal/b")));
    assert_eq!(
        only.keys().collect::<Vec<_>>(),
        vec![Path::new("journal/b/2.jsonl")]
    );
    assert!(files::files(&root, Some(Path::new("journal/none"))).is_empty());
}

#[test]
fn write_makes_folders_below_an_existing_root_only() {
    let root = tmp("write").join("shared");
    let p = root.join("journal/dev/deep/x.jsonl");
    assert_eq!(
        write(&root, &p, b"x\n"),
        Err(Error::Missing(root.display().to_string()))
    );
    assert!(!root.exists(), "the root is never made");
    fs::create_dir(&root).unwrap();
    write(&root, &p, b"x\n").unwrap();
    assert_eq!(fs::read(&p).unwrap(), b"x\n");
    // Replacing a file.
    write(&root, &p, b"longer\n").unwrap();
    assert_eq!(fs::read(&p).unwrap(), b"longer\n");
    assert_eq!(
        all_files(&root),
        vec![PathBuf::from("journal/dev/deep/x.jsonl")],
        "no temp file left"
    );
}

#[test]
fn write_refuses_a_path_outside_its_root() {
    let base = tmp("outside");
    let root = base.join("shared");
    fs::create_dir(&root).unwrap();
    let e = write(&root, &base.join("elsewhere/x.jsonl"), b"x").unwrap_err();
    assert!(
        matches!(e, Error::Other(ref s) if s.contains("outside")),
        "{e}"
    );
    assert!(!base.join("elsewhere").exists());
}

#[test]
fn write_when_a_folder_on_the_way_is_a_file() {
    let root = tmp("blocked");
    put(&root, Path::new("journal"), b"not a folder");
    assert!(write(&root, &root.join("journal/dev/x.jsonl"), b"x").is_err());
}

#[test]
fn write_atomic_replaces_and_makes_folders() {
    let d = tmp("atomic");
    let p = d.join("a/b/f.json");
    write_atomic(&p, b"one").unwrap();
    write_atomic(&p, b"two").unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), "two");
    assert_eq!(all_files(&d), vec![PathBuf::from("a/b/f.json")]);
}

#[test]
fn write_atomic_in_needs_its_folder() {
    let d = tmp("atomic_in");
    assert!(write_atomic_in(&d.join("none/f"), b"x").is_err());
    assert!(!d.join("none").exists());
    write_atomic_in(&d.join("f"), b"").unwrap();
    assert_eq!(fs::read(d.join("f")).unwrap(), b"");
}

#[test]
fn concurrent_atomic_writes_never_mix() {
    let d = tmp("race");
    let p = d.join("f.jsonl");
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let p = p.clone();
            std::thread::spawn(move || {
                let body = vec![b'a' + i as u8; 10_000 + i];
                for _ in 0..20 {
                    write_atomic(&p, &body).unwrap();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let got = fs::read(&p).unwrap();
    assert!(
        got.iter().all(|b| *b == got[0]),
        "one writer's whole content"
    );
    assert_eq!(got.len(), 10_000 + (got[0] - b'a') as usize);
    assert_eq!(all_files(&d), vec![PathBuf::from("f.jsonl")]);
}

#[test]
fn read_errors_name_the_file() {
    let d = tmp("read");
    let e = read(&d.join("none.jsonl")).unwrap_err();
    assert!(e.to_string().contains("none.jsonl"));
    put(&d, Path::new("x"), b"bytes");
    assert_eq!(read(&d.join("x")).unwrap(), b"bytes");
}

#[test]
fn freshness() {
    let d = tmp("fresh");
    put(&d, Path::new("new"), b"x");
    put(&d, Path::new("old"), b"x");
    age(&d.join("old"));
    assert!(fresh(&d.join("new")));
    assert!(!fresh(&d.join("old")));
    assert!(!fresh(&d.join("missing")));
    assert_eq!(FRESH.as_secs(), 30);
}

#[test]
fn own_root_is_made_when_missing() {
    let d = tmp("own").join("a/b/data");
    own_root(&d).unwrap();
    assert!(d.is_dir());
    own_root(&d).unwrap();
}

#[test]
fn rel_text_uses_slashes() {
    assert_eq!(
        rel_text(&Path::new("journal").join("dev").join("x.jsonl")),
        "journal/dev/x.jsonl"
    );
    assert_eq!(rel_text(Path::new("")), "");
}
