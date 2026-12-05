//! The journal (§3, §5, §19): batches written under the lock with `seq`
//! following on, the tolerant reader, the signature, the local cache.

mod common;

use common::*;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use sync_files::journal::{batch_rel, seq_of_name, valid_device};
use sync_files::{Journal, files};

/// Write `n` events of `device` in one batch; returns their ids.
fn add(j: &Journal, device: &str, n: usize) -> Vec<String> {
    j.append(device, n, |first, ts| {
        let mut text = String::new();
        let mut ids = Vec::new();
        for i in 0..n as u64 {
            let id = format!("e-{device}-{}", first + i);
            text.push_str(
                &json!({"id": id, "device": device, "seq": first + i, "ts": ts.timestamp_millis()})
                    .to_string(),
            );
            text.push('\n');
            ids.push(id);
        }
        Ok((text, ids))
    })
    .unwrap()
}

fn ids(j: &Journal) -> Vec<String> {
    let mut v: Vec<String> = j
        .read(|e: &Value| e["id"].as_str().unwrap_or(""))
        .events
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect();
    v.sort();
    v
}

fn journal(root: &Path) -> Journal {
    Journal::new(root.join("data"), root.join("local"))
}

#[test]
fn batches_follow_on_and_name_their_last_seq() {
    let root = tmp("jbatch");
    let j = journal(&root);
    add(&j, "mac-aaaa", 2);
    add(&j, "mac-aaaa", 3);
    assert_eq!(j.last_seq("mac-aaaa"), 5);
    assert_eq!(j.last_seq("other"), 0);
    let names = names(j.root());
    assert_eq!(names.len(), 2);
    let last = names
        .iter()
        .map(|p| seq_of_name(&p.file_name().unwrap().to_string_lossy()).unwrap())
        .max();
    assert_eq!(last, Some(5));
    assert_eq!(ids(&j).len(), 5);
}

#[test]
fn an_empty_batch_writes_nothing_and_a_bad_device_is_refused() {
    let root = tmp("jempty");
    let j = journal(&root);
    let back = j
        .append("mac-aaaa", 0, |_, _| Ok((String::new(), 7)))
        .unwrap();
    assert_eq!(back, 7);
    assert!(names(j.root()).is_empty());
    assert!(j.append("../x", 1, |_, _| Ok(("{}\n".into(), ()))).is_err());
    assert!(
        j.append("mac", 1, |_, _| Err::<(String, ()), _>("no".into()))
            .is_err()
    );
    assert!(names(j.root()).is_empty());
}

#[test]
fn device_ids_and_names() {
    for ok in ["mac-a1b2", "phone_1", "a.b", "X9"] {
        assert!(valid_device(ok), "{ok}");
    }
    for bad in ["", ".hidden", "a/b", "a b", "é", &"x".repeat(65)] {
        assert!(!valid_device(bad), "{bad}");
    }
    let ts = chrono::DateTime::parse_from_rfc3339("2026-12-04T12:00:00.123Z")
        .unwrap()
        .to_utc();
    let rel = batch_rel("mac", ts, 42);
    assert_eq!(
        files::rel_text(&rel),
        "journal/mac/20261204T120000123Z-000042.jsonl"
    );
    assert_eq!(seq_of_name("20261204T120000123Z-000042.jsonl"), Some(42));
    assert_eq!(
        seq_of_name("20261204T120000123Z-000042~8601ec8c.jsonl"),
        Some(42)
    );
    assert_eq!(seq_of_name("notes.jsonl"), None);
}

#[test]
fn last_seq_reads_files_named_otherwise() {
    let root = tmp("jold");
    let j = journal(&root);
    put(
        j.root(),
        Path::new("journal/mac/old.jsonl"),
        b"{\"id\":\"a\",\"device\":\"mac\",\"seq\":9}\n",
    );
    assert_eq!(j.last_seq("mac"), 9);
    add(&j, "mac", 1);
    assert_eq!(j.last_seq("mac"), 10);
}

#[test]
fn the_reader_is_tolerant() {
    let root = tmp("jtolerant");
    let j = journal(&root);
    add(&j, "mac", 2);
    // A copy of the same events (a kept copy): read once.
    let first = names(j.root())[0].clone();
    let bytes = fs::read(j.root().join(&first)).unwrap();
    put(j.root(), &first.with_file_name("x~12345678.jsonl"), &bytes);
    // A bad line, then a line being written.
    put(
        j.root(),
        Path::new("journal/b/1.jsonl"),
        b"{\"id\":\"b1\"}\nnot json\n{\"id\":\"b2\"}\n{\"id\":\"b3",
    );
    let r = j.read(|e: &Value| e["id"].as_str().unwrap_or(""));
    let mut got: Vec<&str> = r.events.iter().map(|e| e["id"].as_str().unwrap()).collect();
    got.sort();
    assert_eq!(got, ["b1", "b2", "e-mac-1", "e-mac-2"]);
    assert_eq!(r.issues.len(), 1);
    assert_eq!(r.issues[0].line, 2);
}

#[test]
fn the_signature_changes_when_a_file_comes_grows_or_goes() {
    let root = tmp("jsig");
    let j = journal(&root);
    let s0 = j.signature();
    add(&j, "mac", 1);
    let s1 = j.signature();
    assert_ne!(s0, s1);
    assert_eq!(s1, j.signature());
    let f = j.root().join(&names(j.root())[0]);
    let mut b = fs::read(&f).unwrap();
    b.extend_from_slice(b"{\"id\":\"z\"}\n");
    fs::write(&f, &b).unwrap();
    let s2 = j.signature();
    assert_ne!(s1, s2);
    fs::remove_file(&f).unwrap();
    assert_ne!(s2, j.signature());
}

#[test]
fn the_cache_reads_the_same_and_follows_every_change() {
    let root = tmp("jcache");
    let cache = root.join("local/journal.cache");
    let plain = journal(&root);
    let cached = journal(&root).cache(&cache);
    add(&plain, "mac", 3);
    add(&plain, "mac", 2);
    assert_eq!(ids(&cached), ids(&plain));
    assert!(cache.exists());
    // A new file: appended.
    let before = fs::metadata(&cache).unwrap().len();
    add(&plain, "phone", 1);
    assert_eq!(ids(&cached), ids(&plain));
    assert!(fs::metadata(&cache).unwrap().len() > before);
    // A file completed (a longer copy came): read again.
    let f = plain.root().join(&names(plain.root())[0]);
    let mut b = fs::read(&f).unwrap();
    b.extend_from_slice(b"{\"id\":\"late\"}\n");
    fs::write(&f, &b).unwrap();
    assert_eq!(ids(&cached), ids(&plain));
    assert!(ids(&cached).contains(&"late".to_string()));
    // A file gone (filed in a pack): the cache forgets it.
    fs::remove_file(&f).unwrap();
    assert_eq!(ids(&cached), ids(&plain));
    // A damaged cache is only a copy: ignored and rewritten.
    let mut c = fs::read(&cache).unwrap();
    c.truncate(c.len() / 2);
    fs::write(&cache, &c).unwrap();
    assert_eq!(ids(&cached), ids(&plain));
    fs::write(&cache, b"garbage").unwrap();
    assert_eq!(ids(&cached), ids(&plain));
    assert_eq!(ids(&cached), ids(&plain));
}

#[cfg(unix)]
#[test]
fn the_cache_spares_reading_every_file() {
    let root = tmp("jcachefast");
    let cache = root.join("local/journal.cache");
    let j = journal(&root).cache(&cache);
    for _ in 0..50 {
        add(&j, "mac", 1);
    }
    assert_eq!(ids(&j).len(), 50);
    // Files unreadable now, the cache still has them: same lengths, same bytes.
    for rel in names(j.root()) {
        let p = j.root().join(rel);
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o000)).unwrap();
    }
    assert_eq!(ids(&j).len(), 50);
}

#[test]
fn concurrent_readers_and_writers_agree() {
    let root = tmp("jconc");
    let cache = root.join("local/journal.cache");
    let j = journal(&root).cache(&cache);
    std::thread::scope(|s| {
        for t in 0..4 {
            let j = j.clone();
            s.spawn(move || {
                for _ in 0..10 {
                    add(&j, &format!("d{t}"), 2);
                    let _ = ids(&j);
                }
            });
        }
    });
    assert_eq!(ids(&j).len(), 80);
    assert_eq!(ids(&journal(&root)).len(), 80);
    for t in 0..4 {
        assert_eq!(j.last_seq(&format!("d{t}")), 20);
    }
}
