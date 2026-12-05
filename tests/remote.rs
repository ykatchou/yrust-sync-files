//! The sync through a cloud API (§17), on an in-memory cloud.

mod common;

use chrono::{Duration, Utc};
use common::*;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use sync_files::files::rel_text;
use sync_files::{Change, Error, Own, Remote, RemoteList, beside, safe_rel, sync_remote};

fn sync(data: &Path, cloud: &mut FakeCloud, list: &mut RemoteList) -> sync_files::Report {
    sync_remote(data, None, cloud, list, true, &safe_of(data)).unwrap()
}

fn local_rels(data: &Path) -> BTreeSet<String> {
    names(data).iter().map(|p| rel_text(p)).collect()
}

#[test]
fn two_devices_meet_and_ids_are_compared_once() {
    let root = tmp("cloud");
    let mut cloud = FakeCloud::default();
    let (a, b) = (root.join("a"), root.join("b"));
    let (mut la, mut lb) = (RemoteList::default(), RemoteList::default());
    write_event(&a, "mac-aaaa", 1, "{}");
    assert_eq!(sync(&a, &mut cloud, &mut la).pushed.len(), 1);
    assert_eq!(sync(&b, &mut cloud, &mut lb).pulled.len(), 1);
    write_event(&b, "phone-bbbb", 1, "{}");
    sync(&b, &mut cloud, &mut lb);
    sync(&a, &mut cloud, &mut la);
    assert_eq!(contents(&a), contents(&b));
    let reads = cloud.reads;
    assert!(!sync(&a, &mut cloud, &mut la).changed());
    assert!(!sync(&b, &mut cloud, &mut lb).changed());
    assert_eq!(cloud.reads, reads, "nothing new: nothing read");
    assert_eq!(cloud.rels(), local_rels(&a));
}

#[test]
fn incremental_after_the_first_listing() {
    let root = tmp("incr");
    let mut cloud = FakeCloud::default();
    let a = root.join("a");
    let mut la = RemoteList::default();
    write_event(&a, "mac", 1, "{}");
    sync(&a, &mut cloud, &mut la);
    assert_eq!(cloud.listings, 1);
    assert!(la.token.is_some() && la.full_at.is_some());
    for seq in 2..5 {
        write_event(&a, "mac", seq, "{}");
        sync(&a, &mut cloud, &mut la);
    }
    assert_eq!(cloud.listings, 1, "changes only");
    la.full_at = Some(Utc::now() - Duration::hours(25));
    sync(&a, &mut cloud, &mut la);
    assert_eq!(cloud.listings, 2, "a whole listing once a day");
}

#[test]
fn a_failing_change_feed_falls_back_to_a_listing() {
    let root = tmp("feed");
    let mut cloud = FakeCloud::default();
    let (a, b) = (root.join("a"), root.join("b"));
    let (mut la, mut lb) = (RemoteList::default(), RemoteList::default());
    sync(&b, &mut cloud, &mut lb);
    write_event(&a, "mac", 1, "{}");
    sync(&a, &mut cloud, &mut la);
    cloud.changes_fail = true;
    assert_eq!(sync(&b, &mut cloud, &mut lb).pulled.len(), 1);
    assert_eq!(cloud.listings, 3);
}

#[test]
fn a_lost_state_costs_a_listing_not_a_download() {
    let root = tmp("lost");
    let mut cloud = FakeCloud::default();
    let a = root.join("a");
    for seq in 1..=5 {
        write_event(&a, "mac", seq, "{}");
    }
    sync(&a, &mut cloud, &mut RemoteList::default());
    let reads = cloud.reads;
    let r = sync(&a, &mut cloud, &mut RemoteList::default());
    assert!(!r.changed());
    assert_eq!(cloud.reads, reads);
    assert_eq!(cloud.files.len(), 5, "nothing uploaded twice");
}

#[test]
fn a_wiped_cloud_is_refilled() {
    let root = tmp("wiped");
    let a = root.join("a");
    let mut la = RemoteList::default();
    write_event(&a, "mac-aaaa", 1, "{}");
    write_event(&a, "mac-aaaa", 2, "{}");
    sync(&a, &mut FakeCloud::default(), &mut la);
    la.full_at = None;
    assert_eq!(sync(&a, &mut FakeCloud::default(), &mut la).pushed.len(), 2);
}

#[test]
fn a_file_trashed_in_the_cloud_is_put_back() {
    let root = tmp("trashed");
    let mut cloud = FakeCloud::default();
    let a = root.join("a");
    let mut la = RemoteList::default();
    let rel = write_event(&a, "mac", 1, "{}");
    write_event(&a, "mac", 2, "{}");
    sync(&a, &mut cloud, &mut la);
    cloud.remove(&rel_text(&rel));
    assert_eq!(cloud.rels().len(), 1);
    assert_eq!(
        sync(&a, &mut cloud, &mut la).pushed,
        vec![rel.clone()],
        "seen through the change feed"
    );
    assert_eq!(cloud.rels(), local_rels(&a));
}

#[test]
fn refresh_forgets_what_is_gone() {
    let mut cloud = FakeCloud::default();
    let x = cloud.create("journal/a/x.jsonl", b"x\n").unwrap();
    let y = cloud.create("journal/a/y.jsonl", b"y\n").unwrap();
    let mut list = RemoteList::default();
    list.refresh(&mut cloud).unwrap();
    list.settled.extend([x.id.clone(), y.id.clone()]);
    cloud.gone.push(x.id.clone());
    list.refresh(&mut cloud).unwrap();
    assert!(!list.files.contains_key(&x.id) && !list.settled.contains(&x.id));
    assert!(list.settled.contains(&y.id));
    // A whole listing drops what it no longer sees, settled ids included.
    list.settled.insert("ghost".into());
    list.full_at = None;
    list.refresh(&mut cloud).unwrap();
    assert_eq!(list.settled, BTreeSet::from([y.id.clone()]));
    assert_eq!(list.files.len(), 1);
}

#[test]
fn changes_report_files_and_removals() {
    let mut cloud = FakeCloud::default();
    let t = cloud.start_token().unwrap();
    let x = cloud.create("journal/a/x.jsonl", b"x\n").unwrap();
    cloud.remove("journal/a/x.jsonl");
    let (changes, next) = cloud.changes(&t).unwrap();
    assert_eq!(changes, vec![Change::File(x.clone()), Change::Gone(x.id)]);
    assert!(cloud.changes(&next).unwrap().0.is_empty());
}

#[test]
fn differing_contents_are_both_kept() {
    let root = tmp("cdiff");
    let a = root.join("a");
    let mut cloud = FakeCloud::default();
    let mut la = RemoteList::default();
    let rel = write_event(&a, "mac-aaaa", 1, "{\"mine\":true}");
    let mine = fs::read(a.join(&rel)).unwrap();
    let theirs = b"{\"other\":true,\"pad\":1}\n".to_vec();
    cloud.create(&rel_text(&rel), &theirs).unwrap();
    let r = sync(&a, &mut cloud, &mut la);
    assert_eq!(r.diverged, vec![rel.clone()]);
    assert_eq!(fs::read(a.join(&rel)).unwrap(), mine, "ours untouched");
    assert_eq!(fs::read(a.join(beside(&rel, &theirs))).unwrap(), theirs);
    assert_eq!(names(&a).len(), 3, "ours, theirs kept, ours kept");
    let reads = cloud.reads;
    sync(&a, &mut cloud, &mut la);
    assert_eq!(cloud.reads, reads, "an id is compared once");
    assert_eq!(cloud.rels(), local_rels(&a), "same files on both sides");
}

#[test]
fn a_longer_remote_copy_wins_and_unsafe_names_are_ignored() {
    let root = tmp("clong");
    let a = root.join("a");
    let mut cloud = FakeCloud::default();
    let rel = write_event(&a, "mac-aaaa", 1, "{}");
    let longer = [fs::read(a.join(&rel)).unwrap().as_slice(), b"{\"v\":1}\n"].concat();
    cloud.create(&rel_text(&rel), &longer).unwrap();
    for bad in [
        "journal/../../evil.jsonl",
        "journal/a/../../evil.jsonl",
        "elsewhere/x.jsonl",
        "/journal/abs.jsonl",
        "journal/a/.hidden.jsonl",
        "journal/a/x.txt",
        "journal",
        "",
    ] {
        cloud.create(bad, b"x\n").unwrap();
    }
    let r = sync(&a, &mut cloud, &mut RemoteList::default());
    assert_eq!(r.pulled, vec![rel.clone()]);
    assert_eq!(fs::read(a.join(&rel)).unwrap(), longer);
    assert!(!root.join("evil.jsonl").exists());
    assert_eq!(all_files(&a), vec![rel], "nothing else written");
}

#[test]
fn safe_names() {
    for ok in [
        "journal/d/x.jsonl",
        "journal/d/sub/x~0a1b2c3d.jsonl",
        "journal/x.jsonl",
    ] {
        assert_eq!(safe_rel(ok), Some(PathBuf::from(ok)), "{ok}");
    }
    for bad in [
        "journal/d/.x.jsonl",
        "journal/../x.jsonl",
        "journal/./x.jsonl",
        "journal//x.jsonl",
        "/journal/x.jsonl",
        "journal\\..\\x.jsonl",
        "journal/d/x.json",
        "other/x.jsonl",
        "journal/",
        "",
    ] {
        assert_eq!(safe_rel(bad), None, "{bad}");
    }
}

#[test]
fn our_longer_copy_goes_up_beside_theirs() {
    // Remote files are never replaced: a longer copy here is uploaded as a kept copy.
    let root = tmp("ourslonger");
    let a = root.join("a");
    let mut cloud = FakeCloud::default();
    let rel = write_event(&a, "mac", 1, "{\"a long\":\"event\"}");
    let mine = fs::read(a.join(&rel)).unwrap();
    cloud.create(&rel_text(&rel), &mine[..6]).unwrap();
    let r = sync(&a, &mut cloud, &mut RemoteList::default());
    let kept = beside(&rel, &mine);
    assert_eq!(r.pushed, vec![kept.clone()]);
    assert_eq!(fs::read(a.join(&rel)).unwrap(), mine, "ours untouched");
    assert_eq!(
        fs::read(a.join(&kept)).unwrap(),
        mine,
        "the same name here too"
    );
    assert_eq!(cloud.rels(), local_rels(&a));
}

#[test]
fn two_uploads_under_one_name_are_both_brought_in() {
    let root = tmp("twoup");
    let b = root.join("b");
    let mut cloud = FakeCloud::default();
    let rel = "journal/mac/x.jsonl";
    let (one, two) = (b"{\"one\":1}\n".to_vec(), b"{\"two\":22}\n".to_vec());
    cloud.create(rel, &one).unwrap();
    cloud.create(rel, &two).unwrap();
    let mut lb = RemoteList::default();
    let r = sync(&b, &mut cloud, &mut lb);
    assert_eq!(r.diverged, vec![PathBuf::from(rel)]);
    let here = contents(&b);
    assert!(here.values().any(|c| *c == one) && here.values().any(|c| *c == two));
    assert_eq!(cloud.rels(), local_rels(&b));
    assert!(!sync(&b, &mut cloud, &mut lb).changed());
}

#[test]
fn an_empty_remote_file_does_not_stand_for_ours() {
    let root = tmp("empty");
    let (a, b) = (root.join("a"), root.join("b"));
    let mut cloud = FakeCloud::default();
    let rel = write_event(&a, "mac", 1, "{}");
    cloud.create(&rel_text(&rel), b"").unwrap();
    assert_eq!(
        sync(&a, &mut cloud, &mut RemoteList::default()).pushed,
        vec![rel.clone()]
    );
    assert_eq!(
        sync(&b, &mut cloud, &mut RemoteList::default()).pulled,
        vec![rel.clone()]
    );
    assert_eq!(fs::read(b.join(&rel)).unwrap(), b"{}\n");
}

#[test]
fn pulling_only_uploads_nothing() {
    let root = tmp("pullonly");
    let a = root.join("a");
    let mut cloud = FakeCloud::default();
    write_event(&a, "mac", 1, "{}");
    cloud.create("journal/phone/x.jsonl", b"{}\n").unwrap();
    let r = sync_remote(
        &a,
        None,
        &mut cloud,
        &mut RemoteList::default(),
        false,
        &safe_of(&a),
    )
    .unwrap();
    assert_eq!((r.pulled.len(), r.pushed.len()), (1, 0));
    assert_eq!(cloud.files.len(), 1);
}

#[test]
fn own_files_are_brought_in_under_the_journal_lock() {
    let root = tmp("cown");
    let a = root.join("a");
    let lock_dir = root.join("local");
    let own = Own::new("mac", &lock_dir, "journal.lock");
    let mut cloud = FakeCloud::default();
    cloud.create("journal/phone/x.jsonl", b"{}\n").unwrap();
    sync_remote(
        &a,
        Some(&own),
        &mut cloud,
        &mut RemoteList::default(),
        true,
        &safe_of(&a),
    )
    .unwrap();
    assert!(
        !lock_dir.join("journal.lock").exists(),
        "another device's file: no lock"
    );
    cloud.create("journal/mac/x.jsonl", b"{}\n").unwrap();
    sync_remote(
        &a,
        Some(&own),
        &mut cloud,
        &mut RemoteList::default(),
        true,
        &safe_of(&a),
    )
    .unwrap();
    assert!(lock_dir.join("journal.lock").exists());
}

#[test]
fn a_new_device_without_a_data_folder() {
    let root = tmp("cnew");
    let data = root.join("not/made");
    let mut cloud = FakeCloud::default();
    cloud.create("journal/mac/x.jsonl", b"{}\n").unwrap();
    assert_eq!(
        sync(&data, &mut cloud, &mut RemoteList::default())
            .pulled
            .len(),
        1
    );
    assert!(data.join("journal/mac/x.jsonl").exists());
}

#[test]
fn an_offline_cloud_is_an_error_without_harm() {
    let root = tmp("off");
    let a = root.join("a");
    write_event(&a, "mac-aaaa", 1, "{}");
    let mut cloud = FakeCloud::default();
    cloud.faults.offline = true;
    let mut la = RemoteList::default();
    assert_eq!(
        sync_remote(&a, None, &mut cloud, &mut la, true, &safe_of(&a)).unwrap_err(),
        Error::Other("offline".into())
    );
    assert_eq!(names(&a).len(), 1);
    assert_eq!(la, RemoteList::default(), "the list is unchanged");
}

#[test]
fn a_failed_upload_is_retried_without_duplicates() {
    let root = tmp("failup");
    let a = root.join("a");
    let mut cloud = FakeCloud::default();
    let mut la = RemoteList::default();
    for seq in 1..=3 {
        write_event(&a, "mac", seq, "{}");
    }
    cloud.faults.fail_writes = 1;
    assert!(sync_remote(&a, None, &mut cloud, &mut la, true, &safe_of(&a)).is_err());
    assert_eq!(sync(&a, &mut cloud, &mut la).pushed.len(), 3);
    assert_eq!(cloud.files.len(), 3);
    assert_eq!(cloud.rels(), local_rels(&a));
}

#[test]
fn a_short_upload_is_an_error() {
    let root = tmp("short");
    let a = root.join("a");
    write_event(&a, "mac-aaaa", 1, "{\"long enough\":true}");
    let mut cloud = FakeCloud {
        short_upload: true,
        ..Default::default()
    };
    let e = sync_remote(
        &a,
        None,
        &mut cloud,
        &mut RemoteList::default(),
        true,
        &safe_of(&a),
    )
    .unwrap_err();
    assert_eq!(e, Error::ShortUpload(rel_text(&rel_of("mac-aaaa", 1))));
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
    s.list.full_at = Some(Utc::now());
    s.list
        .files
        .insert("id1".into(), ("journal/a/x.jsonl".into(), 3));
    s.list.settled.insert("id1".into());
    let json = serde_json::to_value(&s).unwrap();
    assert_eq!(json["account"], "me");
    assert_eq!(json["token"], "7");
    assert_eq!(json["files"]["id1"][1], 3);
    assert_eq!(json["settled"][0], "id1");
    let back: State = serde_json::from_value(json).unwrap();
    assert_eq!(back.list, s.list);
    // An older or partial state reads with defaults.
    let old: State = serde_json::from_str("{\"account\":\"me\",\"token\":\"1\"}").unwrap();
    assert_eq!(
        (old.list.token.as_deref(), old.list.files.len()),
        (Some("1"), 0)
    );
}
