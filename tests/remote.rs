//! The sync through a cloud API (§17), on an in-memory cloud.

mod common;

use chrono::{Duration, Utc};
use common::*;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration as Std, SystemTime};
use sync_files::files::rel_text;
use sync_files::{
    Change, Error, Journal, Own, Policy, Remote, RemoteFile, RemoteList, Safe, beside, pack,
    safe_rel, sync_remote,
};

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
    assert_eq!(
        cloud.files.len(),
        2,
        "the refused one is skipped, the others go up"
    );
    assert_eq!(sync(&a, &mut cloud, &mut la).pushed.len(), 1);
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

/// A cloud with faults of its own: deletes refused, reads cut in half,
/// uploads refused after some.
struct Odd {
    inner: FakeCloud,
    fail_delete: bool,
    half_reads: bool,
    creates_left: usize,
    /// Uploads refused so far.
    refused: usize,
}

impl Odd {
    fn new(inner: FakeCloud) -> Self {
        Self {
            inner,
            fail_delete: false,
            half_reads: false,
            creates_left: usize::MAX,
            refused: 0,
        }
    }
}

impl Remote for Odd {
    fn can_delete(&self) -> bool {
        self.inner.can_delete()
    }
    fn delete(&mut self, id: &str) -> sync_files::Result<()> {
        if self.fail_delete {
            return Err("delete refused".into());
        }
        self.inner.delete(id)
    }
    fn start_token(&mut self) -> sync_files::Result<String> {
        self.inner.start_token()
    }
    fn list_all(&mut self) -> sync_files::Result<Vec<RemoteFile>> {
        self.inner.list_all()
    }
    fn changes(&mut self, token: &str) -> sync_files::Result<(Vec<Change>, String)> {
        self.inner.changes(token)
    }
    fn read(&mut self, id: &str) -> sync_files::Result<Vec<u8>> {
        let b = self.inner.read(id)?;
        Ok(if self.half_reads {
            b[..b.len() / 2].to_vec()
        } else {
            b
        })
    }
    fn create(&mut self, rel: &str, bytes: &[u8]) -> sync_files::Result<RemoteFile> {
        if self.creates_left == 0 {
            self.refused += 1;
            return Err("upload refused".into());
        }
        self.creates_left -= 1;
        self.inner.create(rel, bytes)
    }
}

/// A device that writes events through a [`Journal`] and packs them.
struct Dev {
    data: PathBuf,
    journal: Journal,
}

impl Dev {
    fn new(root: &Path, name: &str) -> Self {
        let data = root.join(name);
        fs::create_dir_all(&data).unwrap();
        let journal = Journal::new(&data, data.with_extension("local"));
        Self { data, journal }
    }
    fn safe(&self) -> Safe {
        safe_of(&self.data)
    }
    fn write(&self, n: usize) {
        for _ in 0..n {
            self.journal
                .append("a", 1, |seq, _| Ok((format!("{{\"seq\":{seq}}}\n"), ())))
                .unwrap();
        }
    }
    /// Pack as tomorrow: today's files make one pack.
    fn pack(&self) -> PathBuf {
        let policy = Policy {
            min_age: Std::ZERO,
            ..Policy::default()
        };
        let now = SystemTime::now() + Std::from_secs(86_400);
        self.journal
            .pack_at("a", &policy, now)
            .unwrap()
            .pop()
            .unwrap()
    }
    fn plain(&self) -> usize {
        names(&self.data)
            .iter()
            .filter(|p| !pack::is_pack(p))
            .count()
    }
    fn sync(&self, cloud: &mut dyn Remote, list: &mut RemoteList) -> sync_files::Result<()> {
        sync_remote(&self.data, None, cloud, list, true, &self.safe()).map(|_| ())
    }
}

fn traced(safe: &Safe, action: &str) -> usize {
    safe.read_trace()
        .iter()
        .filter(|t| t.action == action)
        .count()
}

#[test]
fn what_a_failed_sync_copied_is_traced() {
    let root = tmp("failtrace");
    let mut cloud = Odd::new(FakeCloud::default());
    cloud
        .inner
        .create("journal/phone/x.jsonl", b"{}\n")
        .unwrap();
    let a = root.join("a");
    for seq in 1..=3 {
        write_event(&a, "mac", seq, "{}");
    }
    cloud.creates_left = 2;
    let r = sync_remote(
        &a,
        None,
        &mut cloud,
        &mut RemoteList::default(),
        true,
        &safe_of(&a),
    );
    assert!(r.is_err(), "the third upload is refused");
    assert_eq!(cloud.inner.files.len(), 3, "one there before, two uploaded");
    let safe = safe_of(&a);
    assert_eq!(traced(&safe, "pulled"), 1);
    assert_eq!(traced(&safe, "pushed"), 2);
}

#[test]
fn local_removals_are_traced_even_when_a_remote_delete_fails() {
    let root = tmp("rmtrace");
    let mut cloud = Odd::new(FakeCloud {
        deletable: true,
        ..Default::default()
    });
    let a = Dev::new(&root, "a");
    let mut list = RemoteList::default();
    a.write(4);
    a.sync(&mut cloud, &mut list).unwrap();
    a.pack();
    let before = a.plain();
    cloud.fail_delete = true;
    assert!(a.sync(&mut cloud, &mut list).is_err());
    let gone = before - a.plain();
    assert!(gone > 0, "files were removed here");
    assert_eq!(traced(&a.safe(), "removed"), gone);
    assert_eq!(a.safe().kept().len(), gone, "each one kept in the attic");
}

#[test]
fn a_download_cut_short_fails_and_the_next_sync_completes_it() {
    let root = tmp("cut");
    let mut cloud = Odd::new(FakeCloud::default());
    let (a, b) = (root.join("a"), root.join("b"));
    let (mut la, mut lb) = (RemoteList::default(), RemoteList::default());
    write_event(&a, "mac", 1, "{\"some\":\"event\"}");
    sync_remote(&a, None, &mut cloud, &mut la, true, &safe_of(&a)).unwrap();
    cloud.half_reads = true;
    write_event(&b, "phone", 1, "{\"other\":\"event\"}");
    let e = sync_remote(&b, None, &mut cloud, &mut lb, true, &safe_of(&b)).unwrap_err();
    assert_eq!(
        e,
        Error::Other(format!(
            "download cut short: {}",
            rel_text(&rel_of("mac", 1))
        ))
    );
    assert!(
        !b.join(rel_of("mac", 1)).exists(),
        "never taken for the file"
    );
    assert_eq!(
        cloud.inner.files.len(),
        2,
        "the rest of the sync went on: b's own file is up"
    );
    assert_eq!(lb.settled.len(), 1, "the cut one is not settled");
    cloud.half_reads = false;
    sync_remote(&b, None, &mut cloud, &mut lb, true, &safe_of(&b)).unwrap();
    sync_remote(&a, None, &mut cloud, &mut la, true, &safe_of(&a)).unwrap();
    assert_eq!(contents(&a), contents(&b));
    assert_eq!(cloud.inner.files.len(), 2, "nothing uploaded twice");
}

#[test]
fn a_damaged_remote_pack_is_read_once_and_nothing_is_removed() {
    let root = tmp("damaged");
    let mut cloud = FakeCloud {
        deletable: true,
        ..Default::default()
    };
    let a = Dev::new(&root, "a");
    let mut list = RemoteList::default();
    a.write(10);
    a.sync(&mut cloud, &mut list).unwrap();
    let p = a.pack();
    // The same name and size, other bytes: it can never be replaced.
    let p = p.strip_prefix(&a.data).unwrap().to_path_buf();
    let mut bad = fs::read(a.data.join(&p)).unwrap();
    let n = bad.len();
    bad[n - 4] ^= 1;
    cloud.create(&rel_text(&p), &bad).unwrap();
    let (plain, remote_files) = (a.plain(), cloud.rels().len());
    for _ in 0..3 {
        let before = cloud.reads;
        let r = sync_remote(&a.data, None, &mut cloud, &mut list, true, &a.safe()).unwrap();
        assert!(cloud.reads - before <= 1, "{} reads", cloud.reads - before);
        assert!(r.removed.is_empty() && r.removed_there.is_empty());
        assert_eq!(a.plain(), plain);
        assert_eq!(cloud.rels().len(), remote_files);
    }
}

#[test]
fn a_pack_with_huge_numbers_is_not_verified_and_does_not_panic() {
    for (len, off) in [(u64::MAX, 2), (1, u64::MAX), (u64::MAX, u64::MAX)] {
        let m = format!(
            "{{\"pack\":1,\"device\":\"a\",\"last_seq\":1,\"len\":1,\"files\":[[\"journal/a/x.jsonl\",{len},\"00\",{off}]]}}\nx"
        );
        assert!(pack::verify(m.as_bytes()).is_none(), "{len} {off}");
    }
    let m = format!(
        "{{\"pack\":1,\"device\":\"a\",\"last_seq\":1,\"len\":{},\"files\":[]}}\nx",
        u64::MAX
    );
    assert!(pack::verify(m.as_bytes()).is_none());
}

// ---------- A file that fails does not keep the others from travelling ----------

/// A cloud one of whose files cannot be read.
struct Unreadable {
    inner: FakeCloud,
    bad: String,
    tries: usize,
}

impl Remote for Unreadable {
    fn start_token(&mut self) -> sync_files::Result<String> {
        self.inner.start_token()
    }
    fn list_all(&mut self) -> sync_files::Result<Vec<RemoteFile>> {
        self.inner.list_all()
    }
    fn changes(&mut self, token: &str) -> sync_files::Result<(Vec<Change>, String)> {
        self.inner.changes(token)
    }
    fn read(&mut self, id: &str) -> sync_files::Result<Vec<u8>> {
        if id == self.bad {
            self.tries += 1;
            return Err("read refused".into());
        }
        self.inner.read(id)
    }
    fn create(&mut self, rel: &str, bytes: &[u8]) -> sync_files::Result<RemoteFile> {
        self.inner.create(rel, bytes)
    }
}

#[test]
fn one_remote_file_that_cannot_be_read_does_not_stop_the_others() {
    let root = tmp("onebad");
    let mut inner = FakeCloud::default();
    let bad = inner.create("journal/mac/1.jsonl", b"{\"n\":1}\n").unwrap();
    inner.create("journal/mac/2.jsonl", b"{\"n\":2}\n").unwrap();
    let mut cloud = Unreadable {
        inner,
        bad: bad.id.clone(),
        tries: 0,
    };
    let b = root.join("b");
    let mut lb = RemoteList::default();
    write_event(&b, "phone", 1, "{}");
    let e = sync_remote(&b, None, &mut cloud, &mut lb, true, &safe_of(&b)).unwrap_err();
    assert_eq!(e, Error::Other("read refused".into()));
    assert!(!b.join("journal/mac/1.jsonl").exists());
    assert!(
        b.join("journal/mac/2.jsonl").exists(),
        "the next file was still pulled"
    );
    assert_eq!(cloud.inner.files.len(), 3, "and ours still uploaded");
    assert!(!lb.settled.contains(&bad.id), "the bad one is not settled");
    assert_eq!(cloud.tries, 1);
    // Once it reads again, the next sync brings it.
    sync(&b, &mut cloud.inner, &mut lb);
    assert_eq!(local_rels(&b), cloud.inner.rels());
    assert_eq!(cloud.inner.files.len(), 3, "nothing uploaded twice");
}

#[test]
fn three_remote_failures_in_a_row_stop_the_sync() {
    let root = tmp("threebad");
    let a = root.join("a");
    let mut cloud = Odd::new(FakeCloud::default());
    for seq in 1..=6 {
        write_event(&a, "mac", seq, "{}");
    }
    cloud.creates_left = 0;
    let mut la = RemoteList::default();
    assert!(sync_remote(&a, None, &mut cloud, &mut la, true, &safe_of(&a)).is_err());
    assert_eq!(cloud.refused, 3, "the other uploads are not even tried");
    cloud.creates_left = usize::MAX;
    sync_remote(&a, None, &mut cloud, &mut la, true, &safe_of(&a)).unwrap();
    assert_eq!(cloud.inner.files.len(), 6);
}
