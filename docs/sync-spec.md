# Folder sync spec: sharing an append-only journal through a synced folder

A reusable specification for sharing an app's data between devices (desktop,
CLI, phone…) **without a server**: through a folder that a third-party sync app
keeps up to date (Google Drive, Dropbox, iCloud Drive, OneDrive, Syncthing, or
Autosync / FolderSync on Android — §1–16), or directly through the API of the
user's own cloud storage, with nothing to install or set (§17).

This file is the same in every app that follows it (and in the
`yrust-sync-files` crate); what each app writes in the journal is its own
`journal-format.md`.

The Rust implementation is the **`yrust-sync-files`** crate (library
`sync_files`), used by both apps: `Journal` (§3, §5: writing batches,
`last_seq`, the tolerant reader, the signature; packs §18; the cache §19),
`Mirror` + `Shared` / `FsShared` (§6–§9, §10's document tree through
`Shared`), `folder` (§10), `files` and `DirLock` (§3, §8), `remote` (§17, the
provider being the app's `Remote`), `Safe` (§20: the attic and the trace).
Each app keeps only its side: what its events mean, where its folders are,
its texts, what follows a sync.

| App | Sections | Code |
|---|---|---|
| yvino (wine cellar) | §1–17 (§10's document tree on Android) | Rust: `src/mirror.rs`, `src/cloud.rs` (over the crate), `src/google.rs` (the Google Drive `Remote`); Dart (port): `mobile/lib/core/mirror.dart` (`Shared`, `FsShared`), `mobile/lib/app/tree.dart` + `MainActivity.kt` (document tree), `mobile/lib/core/remote.dart`, `mobile/lib/app/google_drive.dart` |
| ykanban (kanban board) | §1–16 (§10's document tree on Android) | Rust: `core/src/mirror.rs` (over the crate), `core/src/journal.rs`; `mobile/src-tauri/src/tree.rs` + `StoragePlugin.kt` (document tree, a `Shared`) |

The data format each app carries is in its [journal-format.md](journal-format.md).

The words MUST, MUST NOT, SHOULD and MAY are used in their RFC 2119 sense.

---

## 1. Goals

| Goal | Meaning |
|---|---|
| **No loss** | No accepted change is ever lost, whatever the sync app does. |
| **No conflict** | Two devices never have to merge the same file; no user arbitration ever. |
| **Offline first** | Every device reads and writes with no network and no shared folder. |
| **Redundant** | Every device and the shared folder hold *everything*; any one of them can rebuild or repair the others. |
| **Dumb transport** | The shared folder only needs to copy files. No locks, no atomic multi-file operations, no server. |
| **Visible** | A failing sync is shown to the user, never silent, never blocking. |
| **Traceable** | Every file a sync copies, keeps twice or removes is written down on the device, with its length and hash (§20). |
| **Scalable** | Loading and syncing do not grow with the number of writes ever made (§18 packs, §19 cache, §21 heads). |

Non-goals: real-time sharing (seconds to minutes are fine), deleting data,
sharing per-device state (settings, tokens, locks).

**No bad sync can lose everything.** The only removal there is (§18; §21 for
what the heads hold) is of a file whose exact bytes a pack holds, once that pack is verified — whole, and
every file it lists found in it byte for byte — on *both* sides, and after
the file is kept, checked, in the device's attic (§20). So an event that ever
reached a device stays on it, in a file, a verified pack or the attic.

## 2. What the sync app may do (threat model)

The design assumes the sync app — or the user, or the OS — can, at any time:

1. deliver files late, in any order, or not at all for a while;
2. expose a file **while it is being written** (partial content, sometimes ending mid-line);
3. create **conflict copies** next to a file (`name (1).ext`, `name [Conflict].ext`);
4. **delete** files or whole folders (a mistaken delete, a deletion propagated from another device);
5. put back an **older version** of a file (restore, revision rollback);
6. **truncate** a file or replace it with other content;
7. be **stopped / unmounted**: the folder is missing, or empty;
8. sync temporary files before they are renamed.

It never needs to: lock, rename atomically across devices, or preserve
modification times.

## 3. Prerequisite: an append-only journal of immutable files

The sync is only this simple because the data is shaped for it. A client MUST
store its data as follows (full contract: [journal-format.md](journal-format.md)):

- **The state is the replay of events.** Nothing is ever stored as a mutable
  snapshot; an undo is a new event.
- **One new file per write, never modified afterwards**, in the writing
  device's own folder: `journal/<device>/<UTC time>-<last seq>.jsonl`.
  Two devices never write the same path, so a file name has exactly one author.
- **Unique ids.** Each event has a random id (`e-` + 12 chars); each device a
  random id chosen once (`<host>-<4 chars>`), never reused by another device.
- **Per-device sequence.** Each event carries `seq` (1, 2, 3… per device, no
  gaps): gaps reveal lost files.
- **Tolerant reader.** A reader reads every `*.jsonl` under `journal/` (any
  name, any depth, conflict copies included), keeps the first event of each
  id, skips lines it cannot parse (reporting them), ignores an unterminated
  last line (a write in progress), and ignores unknown ops and keys.
- **Order-independent replay.** Replay sorts events by `(ts, device, seq)`
  and applies creations first, so a late file or a skewed clock cannot lose
  an edit. Quantities are sums of deltas, so concurrent moves add up.

Consequence: **the sync is a union of sets of files.** Copying any file to
any place, any number of times, in any order, never changes the meaning of
the data — at worst it adds duplicates, which the reader drops.

## 4. Places

Each device has three places. They MUST be distinct and MUST NOT contain one another. (An app MAY keep its
local state in its data folder, next to `journal/`, when nothing but
`journal/**` is ever copied to or from the shared folder — ykanban does.)

| Place | Content | Shared | Example |
|---|---|---|---|
| **Data folder** (main copy) | `journal/**` — every device's files | no | `~/.yvino`; `<app support>/data` on Android |
| **Local folder** | settings (`config.json`: device id, user, `sync_folder`…), API token, locks, sync status, backup | never | `~/Library/Application Support/yvino`; app support dir |
| **Shared folder** | `journal/**` — a replica | yes | `…/Google Drive/My Drive/yvino` |

Rules:

- The data folder MUST NOT itself live in a synced folder (a client SHOULD warn when it does).
- Nothing per device (locks, git repositories, settings, tokens) goes in the shared folder: sync apps break locks and git repositories.
- The shared folder is optional: without it, the device works alone.

## 5. Writing a change

1. **Pull** (§6 with `push = false`), best effort: brings this device's own
   files from an earlier install back, so `seq` continues instead of restarting.
2. **Append** to the data folder, under this device's journal lock: next `seq`
   = highest `seq` in this device's file names + 1; one new file, written
   whole (§8). **Only this step can fail the change.**
3. **Sync** (§6), best effort.
4. **Back up** (§10), best effort.

A UI SHOULD keep slow work off its main thread. yvino's GUI, before
appending on the UI thread, only pulls **this device's own folder** (cheap,
and skipped if another sync holds the lock — that sync brings the same
files), then does the full sync on a worker right after; the phone awaits a
full sync in a background isolate before and after the action.

## 6. The sync algorithm

Input: the data folder `L`, the shared folder `S`, a flag `push` (default true).

1. If `S` does not exist: **fail** with "shared folder missing". MUST NOT create it.
2. List the candidate files of each side: every regular file under
   `journal/` (any depth) whose name ends in `.jsonl`, does not start with `.`
   (temporary files), and is not empty. Key = path relative to the side's root;
   value = length.
3. For every relative path `p` in the union, in sorted order:

| `L` has `p` | `S` has `p` | Action |
|---|---|---|
| yes | no | if `push`: copy `L/p` → `S/p` (**pushed**) |
| no | yes | copy `S/p` → `L/p` (**pulled**) |
| same length | same length | nothing (files are immutable) |
| `L/p` starts with the bytes of `S/p` | | if `push`: if `S/p` was modified less than **30 s** ago, leave it (**waiting**: the sync app may still be writing it); else copy `L/p` → `S/p` (**pushed**) |
| | `S/p` starts with the bytes of `L/p` | copy `S/p` → `L/p` (**pulled**) |
| otherwise (contents diverge) | | **keep both** (**diverged**): write `S/p`'s content to `L/<stem>~<hash>.jsonl` and, if `push`, `L/p`'s content to `S/<stem>~<hash>.jsonl`, each only if absent. Neither original is touched. |

4. Return the report: pulled, pushed, diverged paths, waiting count.

Notes:

- Files of **every** device are copied, not only this device's: each side
  becomes a full replica, and a file deleted from `S` is put back by the next
  device that syncs.
- Copying into **this device's own folder** (`journal/<my device>/…`) MUST
  hold the device's journal lock, so a concurrent append numbers `seq` after it.
  The lock is taken once the shared side has been read, for the local write
  only (§7): an append never waits for the shared side.
- **Kept copy name:** `<stem>` is the file name without `.jsonl`; `<hash>` is
  the low 32 bits of the **FNV-1a 64** hash of the copied content, as 8
  lowercase hex digits. Every implementation MUST use the same hash, so two
  devices that detect the same divergence write the same name (the sync then
  converges instead of multiplying copies).
  - offset basis `0xcbf29ce484222325`, prime `0x100000001b3`, per byte: `h ^= b; h *= prime` (wrapping 64-bit)
  - test vector: `"a"` → `8601ec8c`
- The comparison by length is enough for immutable files; contents are read
  only when lengths differ.
- **A file that fails** — it cannot be read or written, on either side —
  does not stop the sync: it is skipped, the other files are still handled,
  and the sync ends as failed (§9) with the first error; the next sync tries
  it again. One unreadable file must not keep every other one from
  travelling. After **three** files failed in a row the sync stops there:
  the shared side is likely gone, and each further try may cost a timeout.
- A kept copy's name parses as no batch name; readers and `last_seq` handle it
  like any other file (read, deduplicated by event id).

5. Then, with packs (§18): remove, on each side, the files a pack verified on
   both sides covers — after keeping each one in the attic (§20). Files a
   verified pack covers are not copied in step 3 (the pack carries them).

### Invariants (MUST hold after any sync, whatever happened before)

1. No file is deleted, on either side — except a file a pack verified on both
   sides holds byte for byte, kept in the attic first (§18, §20).
2. No file's content is replaced by content that does not start with it.
3. Every event readable on either side before the sync is readable on both after it (with `push`).
4. Running the sync twice in a row makes the second run change nothing (except waiting files).
5. A failed sync leaves both sides as valid as before (every write is atomic, §8).

## 7. When to sync

| Moment | Who |
|---|---|
| Before and after each write | every client (§5); an interface only pulls its own folder without waiting, or nothing once the device has files of its own (see below) |
| Every few seconds while open (5 s desktop, 4 s phone; 15 s for an Android document tree, listed through its provider) | GUI, API server, phone app |
| When the app comes back to the foreground | phone app |
| Before running a command | CLI (except the commands that sync themselves) |
| Right after the shared folder is set | all |
| On demand ("Sync now", `yvino sync`) | all |

Concurrency:

- **One sync at a time per device**: an exclusive lock file in the local
  folder (`sync.lock`, or another name when the app already uses that one). Periodic syncs use *try-lock* and skip a round when
  another process is syncing; explicit syncs wait.
- Within one process, syncs are serialized (a queue on the phone).
- After a sync that pulled files, the client re-reads the journal (a cheap
  signature — paths + lengths — tells when the files changed) and tells the
  user "updated from another device".

Responsiveness — the shared side may take seconds (a cloud provider
downloading, a phone offline), so:

- **an interface never waits for a sync**: at start it shows the device's own
  copy first, then syncs; a change is made on the device's copy at once, then
  synced. The only wait allowed is the first sync of a device that has no file
  of its own yet (a new install, a reinstall): it brings back the device's
  earlier files, so `seq` continues;
- **a sync never holds the app's data lock while it talks to the shared
  side**: only its local steps (recording changes, replaying the journal) take
  the lock that the app's readers and writers take;
- reading the journal and computing its signature grow with the number of
  files: they run off the interface's thread.

## 8. Writing a file

Every file written by an append or a sync MUST be written as:

1. create the missing parent folders **one by one below the root**, failing
   (as "shared folder missing") if the root is gone — never a recursive
   create from the root: a drive unmounted during a sync must not get a
   plain local folder in its place;
2. write to a temporary name in the same folder, starting with `.` and not
   ending in `.jsonl`, **unique per write** (pid + random): two threads or
   processes may copy the same file at once;
3. flush / fsync the file;
4. check the temporary file's length equals what was written, else remove it
   and fail — before the rename: after it, another writer of the same name
   (a thread, another device through the sync app) may already have replaced
   the final file;
5. rename over the final name;
6. fsync the folder (where the OS allows).

The rule of step 1 is for the shared side. The device's own data folder is
its own: a sync MAY create it when missing (a new device that has written
nothing yet receives everything), and MUST NOT take its absence for a
vanished shared folder.

## 9. Errors and status

- A sync error MUST NOT fail the change that triggered it. It is recorded and
  shown; the next sync catches up.
- Status kept per device (`<local>/sync.json` on desktop, in memory on the phone):

```json
{
  "folder": "/…/My Drive/yvino",
  "last_sync": "2026-12-04T16:53:29Z",
  "error": null,
  "pulled": 17,
  "pushed": 0,
  "diverged": []
}
```

  `last_sync` = last successful sync (kept when a later one fails); `error` =
  why the last one failed, or null; `pulled` / `pushed` = counts of the last
  sync that copied something; `diverged` = files with two kept contents.
- UI: a cloud item showing the folder (short form, e.g. "Google Drive/yvino")
  and the time of the last sync, or ⚠ with the error; its menu: sync now, open
  the folder, stop, choose another folder.

## 10. Setting the shared folder

`set_folder(path)`:

- empty / "off": clear `sync_folder`; the folder's files are kept.
- the path MUST be absolute (`~/` expanded);
- it MUST NOT be inside, or contain, the data folder or the local folder —
  compare **resolved** paths, resolving the nearest existing ancestor when the
  folder does not exist yet (`/var` → `/private/var` on macOS);
- if it does not exist, create it **only if its parent exists** (the sync
  app's folder is there); else fail ("is the sync app running?");
- save the setting, then sync at once (the first sync may copy everything).

A client SHOULD suggest the sync apps' folders it finds (`~/Library/CloudStorage/GoogleDrive-*/My Drive|Mon Drive`, Dropbox, OneDrive, iCloud Drive), skipping stale ones.

On a phone, the shared folder is a folder of the phone kept by a sync app
(two-way sync); the app needs file access to it (Android: "all files access").

On Android, the shared folder MAY instead be a **document tree** picked in the
system's own picker (Storage Access Framework): a folder of any provider that
offers trees — Google Drive, Dropbox, the phone's storage —, its access kept
across restarts (persistable permission), no file permission needed. The
algorithm of §6 is the same, through the provider's document operations
(list a folder, read, create, overwrite); there is no rename, so a file is
written in one stream — a copy cut short is a prefix, completed by the
longer-copy rule. A cloud provider answers from its cache and says when it is
still loading: list again until it is done, so another device's new files
show up. Google Drive's Android app may still serve a stale listing
(not "loading") until it refreshes the folder itself — on its own schedule, or
when the folder is opened in it: a client SHOULD tell the user so. (OneDrive's app offers no trees: use a sync app and a folder of the
phone.)

The sync reaches the shared side through a small store with these operations —
`files` (relative path → length, `journal/**/*.jsonl`, hidden and empty ones
aside), `read`, `write` (whole file, folders made inside the root), `exists`,
`fresh` (changed < 30 s ago, from the listing's last-modified time) and
`reachable` (the tree is still granted: else "choose it again", never a new
folder) — of which a folder of the file system is one implementation and the
document tree another; the algorithm of §6 does not know which. Only plain
`journal/…` paths are sent to the provider. A provider that appends an
extension to a created file's name gets it renamed back. Every provider call
runs off the UI thread. Implementations: ykanban (`mobile/src-tauri/src/tree.rs`,
`StoragePlugin.kt`), yvino (`mobile/lib/app/tree.dart`, `MainActivity.kt`).

The usual setup, then: each computer points at the folder that Google Drive for
desktop keeps (`~/Library/CloudStorage/GoogleDrive-…/My Drive/<app>`), the phone
picks that same folder in Android's picker (Drive › My Drive › `<app>`). No sync
app, no OAuth client of the app's own (§17 is then not needed).

## 11. Backup layer (desktop)

Independent of the sync, each computer keeps a local git repository
(`<local>/backup`) mirroring its data folder:

- after each write and each sync that pulled files: copy new files and files
  that grew; **never replace a file by a shorter one**; commit (message +
  `Device:` / `Origin:` trailers);
- a data file shorter than its backup is reported as damage.

## 12. Checks

A `check` command reports, without changing anything:

- unreadable lines (file, line);
- `seq` gaps per device (lost files);
- files shorter than their backup;
- the shared folder unreachable, or the last sync's error;
- how many files are only here / only there / different (informative);
- a data folder that lives inside a sync app's folder (warning).

## 13. Failure scenarios

| What happens | Result |
|---|---|
| Shared folder missing (sync app stopped, drive unmounted) | Changes are saved locally; ⚠ shown; caught up when it is back. The folder is not recreated. |
| Phone loses "all files access" / sync app uninstalled | Same: the phone works on its own copy. |
| Files deleted from the shared folder | The next device to sync puts them back. |
| Whole shared folder emptied | Same: every device holds everything. |
| File truncated or partially downloaded in the shared folder | The longer copy is put back after 30 s; a partial pulled copy is completed later; the reader ignores an unterminated last line. |
| Older version of a file restored by the sync app | It is a prefix of the newer one: the newer one wins. |
| Conflict copy `name (1).jsonl` | Just another file: replicated, events read once. |
| Same name, different content (corruption, bug) | Both contents kept on both sides, reported as diverged. |
| Two devices write at the same time | Different files: no conflict; quantities add up. |
| App reinstalled with the same device id, empty data folder | The pull before the first write brings its old files back: `seq` continues. |
| Phone app data wiped | The shared folder has everything; the first sync brings it back. |
| Device clock wrong | Replay applies creations first; order among edits follows timestamps. |
| Two syncs at once (threads / processes) | Serialized by `sync.lock`; unique temp names make concurrent copies safe anyway. |
| Crash during a copy | Only a hidden temp file can remain; the final file is whole or absent. |

## 14. Limits

- The journal only grows (small JSON lines; fine for years of personal
  data); packs (§18) keep the number of files down, not the bytes. The attic
  (§20) grows with every file filed away (it is only text, and local).
- Sharing is as fast as the slowest sync app in the chain (seconds to minutes).
- A device id MUST stay unique: copying the local folder (settings) to another
  device would make two writers share a folder and a `seq` sequence.
- With Google Drive "stream files" mode, the shared folder SHOULD be made
  available offline, so reads do not wait for downloads.

## 15. Porting checklist

A new client (another platform, another app reusing this) needs:

- [ ] journal writer: own device folder, one new file per write, `seq` from file names, atomic write with length check (§8), journal lock;
- [ ] tolerant reader (§3) and order-independent replay;
- [ ] `sync(L, S, push)` exactly as §6, same kept-copy hash (test vector `"a"` → `8601ec8c`);
- [ ] pull before write, sync after write, periodic sync, sync on resume (§5, §7);
- [ ] one sync at a time; never on the UI thread;
- [ ] status + visible error, never failing a change (§9);
- [ ] folder setting with the §10 rules;
- [ ] tests (§16).

## 16. Tests every implementation SHOULD have

1. Two devices meet through the folder: a change on A is seen on B after B syncs, and back.
2. Folder missing: the change succeeds, the error is recorded, the folder is not created; when it reappears, the next sync pushes the change. A root that vanishes just before a copy is not recreated either.
3. Folder emptied: a device puts every file back.
4. Truncated copy in the folder: left alone while fresh, then replaced by the full one.
5. Longer copy in the folder that extends the local one: pulled.
6. Diverging contents: originals untouched, both kept on both sides after two syncs, events read once.
7. Reinstall with the same device id: the next write gets the next `seq` (also in the GUI's own-folder-only pull).
8. Folder setting: relative path, inside the data folder (through a symlinked temp dir), missing parent — all refused; a valid one syncs at once.
9. Hash test vector shared with the other implementations.
10. Random scenarios (seeded, reproducible): devices write and sync while the shared side misbehaves (copies cut short, files deleted, folder gone, writes refused); at every step no copy anywhere is anything but a prefix of what its writer wrote, and no local file shrinks or vanishes; once healthy, a few syncs converge everywhere.
11. One file that cannot be read: the others still travel both ways, the sync is reported failed, and the next one brings the file once it reads again; three failures in a row stop the sync.

## 17. Transport through a cloud API (no sync app)

For the general public, a device needs no sync app and no folder: it signs in
to the user's own cloud storage and talks to its API. Same journal, same
invariants (§6); the shared folder is replaced by a **remote store** that only
offers:

| Operation | Google Drive (reference) |
|---|---|
| `start_token()` → a token meaning "now" | `GET changes/startPageToken` |
| `list_all()` → files `{id, rel, size}` | `GET files?spaces=appDataFolder&q=trashed=false` (pages of 1000) |
| `changes(token)` → changed / gone files, next token | `GET changes?spaces=appDataFolder` |
| `read(id)` → bytes | `GET files/{id}?alt=media` |
| `create(rel, bytes)` → `{id, rel, size}` | multipart `POST upload/drive/v3/files`, parent `appDataFolder`, name = `rel` |

There is no update: a remote file, once created, is **immutable**, and is
known by its id. The only delete (optional: `can_delete`, `DELETE files/{id}`)
is of a file a pack verified on both sides holds (§18), read, checked and
kept in the attic first (§20); a remote pack is read once to be verified
(`verified` in the state). The relative path (`journal/<device>/<file>.jsonl`)
is the file's *name*; the store may hold several files with one name (two
devices uploading at once).

### Where

The app's own private space of the user's storage (Google Drive
`appDataFolder`, scope `drive.appdata`): shared by every OAuth client of the
app's project (desktop, Android…), invisible in the Drive UI, no access to the
user's other files, non-sensitive scope (no security audit). No root folder to
create, so no race between two first devices. The user still sees the data in
clear on any computer (`~/.yvino/journal`).

### State kept per device (`<local>/cloud.json`)

`token` (for `changes`), `full_at` (last whole listing), `files` (id → rel,
size: the remote list), `settled` (ids already compared with the local copy),
plus the status fields of §9 and the account e-mail.

### Algorithm

1. **Refresh the remote list**: if a token exists and the last whole listing is
   less than **24 h** old, apply `changes(token)` (a gone file is removed from
   `files` and `settled`); otherwise (or if `changes` fails) take a new
   `start_token()` **first**, then `list_all()`, replace `files`, keep only
   known ids in `settled`.
2. For each remote file `(id, rel, size)`, grouped by `rel` — ignoring a `rel`
   that is not `journal/…/<name>.jsonl` with plain `/`-separated parts (none
   empty, `.` or `..`) and no hidden name (a remote store must not write
   elsewhere), and empty files:

| Local `rel` | Action |
|---|---|
| missing | `read(id)`, write it here (**pulled**) |
| same length | nothing |
| different length, `id` already settled | nothing |
| remote content extends ours | replace ours (**pulled**) |
| ours extends the remote one | upload ours as `<stem>~<hash>.jsonl` (also written here) |
| contents diverge | write theirs here as `<stem>~<hash>.jsonl`; upload ours as `<stem>~<hash>.jsonl` (also written here) (**diverged**) |

   then add `id` to `settled`. Uploads happen only if no non-empty remote file already has that name.
   The bytes a `read` returns MUST be as many as the listed size; else they
   are never taken for the file. A file that fails — bytes cut short, a
   `read` or a local write refused — is skipped as in §6: `id` is not
   settled, the rest of the sync goes on (until three fail in a row), the
   sync ends as failed (§9), and the next one reads it again.
3. **Push**: every local file whose name no non-empty remote file has is uploaded
   (`create`), whatever device wrote it — an empty remote file, an upload that
   failed half-way, stands for nothing; the size the store answers MUST equal
   the bytes sent, else that file failed (skipped as above; the next sync
   compares and repairs).
4. Save the state (also after a failure: the list stays useful).

Consequences: a sync with nothing new costs **one request** (`changes`), reads
nothing and uploads nothing; a remote file is downloaded at most once; if the
app's remote data is deleted (the user removes it in Drive's settings), the
next whole listing sees an empty store and every device uploads everything
again.

### When

As §7, with a longer period for the network (**30 s** while open), and right
after each local write. The phone does not wait for the cloud before a change
(a change must work offline and at once); it shows the cellar first and then
syncs at start, after each change, on resume and every 30 s.

### Sign-in

- Desktop: OAuth 2.0 for installed apps — the system browser, a one-shot
  listener on `127.0.0.1:<random port>`, PKCE (S256), `state` checked,
  `access_type=offline` → refresh token kept in `<local>/google_token.json`
  (mode 0600); access token refreshed when expired; revoked on sign-out.
- Android: the platform's Google sign-in (`google_sign_in`: Credential
  Manager + Authorization API), with the project's *web* client id as
  `serverClientId` and an Android client registered with the app's signing
  key; tokens obtained silently afterwards; a 401 clears the cached token and
  retries once, a second 401 means "signed out".
- Signing out forgets the tokens; the remote files and the local journal stay.
- An expired or revoked sign-in is a sync error like any other (§9): shown,
  never failing a change.

Setup of the project and clients: [google-setup.md](google-setup.md).

### Tests (in addition to §16, with an in-memory remote)

1. Two devices meet through the remote; a second sync with nothing new reads nothing.
2. Remote data wiped: everything is uploaded again; a reinstalled device gets its files back and `seq` continues.
3. Diverging contents: both kept, the same names on both sides, each remote id read once.
4. A longer remote copy replaces ours; unsafe remote names are ignored.
5. The remote unreachable: the sync fails, the local journal is untouched.
6. The state survives a save / load round trip.
7. An empty remote file under one of our names: ours is uploaded beside it, and another device gets the content.

## 18. Packs: fewer files

One file per write keeps devices from ever writing the same file — but every
load, signature and sync listing then costs one file more per write, forever
(opening a file costs far more than parsing it). A device therefore gathers
its own older files into **packs**.

### Format

`journal/<device>/pack-<last seq:06>-<hash8>.jsonl` — `<hash8>` as a kept
copy's (§6) of the body. First line, the **manifest**:

```json
{"pack":1,"device":"mac-a1b2","last_seq":120,"len":48213,"files":[["journal/mac-a1b2/20261204T120000123Z-000001.jsonl",213,"af63dc4c8601ec8c",0],…]}
```

then the **body**, `len` bytes: the files it holds, whole, one after the
other; entry `[rel, len, hash, offset]` says that `rel` is
`body[offset .. offset+len]` and that the **FNV-1a 64** of those bytes
(16 lowercase hex digits, `"a"` → `af63dc4c8601ec8c`) is `hash`. A reader
reads the body like any journal file (the manifest line is not an event).
`last_seq` reads it from the name.

A pack is **verified** when its length is the manifest line + `len` and
every entry's slice has the entry's hash. A pack that is not verified covers
nothing: it is copied like any file, and nothing is ever removed on its word.

### Making one (the device's own files only, under its journal lock)

Packs follow the calendar (UTC days, read from the files' names), so that a
device keeps about one file per day of the last month or two and one per
month before, whatever it writes:

- the files of the day in progress stay as they are, and so does any file
  younger than `min_age` (1 h: it has not travelled yet);
- a past day gets **one pack**: all its files and packs not yet held by a
  pack — a day with one file keeps it;
- a month whose **last day** is more than `daily_days` (30) days old gets its
  **month's pack**: the month's files and day packs (and a former month pack,
  when a file came late), all of them, into one new pack. Not before: made
  as each day got old, the month's pack would be written again day after
  day, every former one going to the attic (§20) — many times the journal;
- a pack made before spanning several days (the former count-based packs)
  waits for its month and goes into it whole (into its last day's month);
- a new pack always holds **every** file and pack it replaces, so it covers
  each of them by the rule below (no other kind of coverage exists);
- the pack is verified as built, written (§8), read back and compared;
- **nothing is removed then**: its files stay until a sync finds the pack
  verified on both sides.

### Covered files

A plain file is **covered** when a verified pack lists its path and length
(and, before any removal, its hash). A pack is covered (superseded) when
another verified pack lists every file it lists — the larger, or, both
listing the same, the one with the greater name, so two packs never cover
each other.

A pack covers files of **its own folder** only (`journal/<device>/`, where
it is): an entry naming a file of another folder covers nothing, and a pack
supersedes only packs of its folder. (A device packs its own files; a pack
that took another folder's files away would take that device's last `seq`
with them, §5.)

- A sync (§6, §17) does not copy a covered file: the pack carries it.
- A sync removes a covered file from a side only when **all** of these hold:
  the covering pack is present and verified **on both sides** of this sync;
  the file's bytes on that side have the entry's length and hash; the file is
  kept in the attic first (§20); the removal is traced. Its own folder's
  files are removed under the journal lock.
- A shared store that cannot remove (or a cloud API without delete) keeps its
  covered files: harmless, they are not copied back — nor read.
- An implementation MAY remember that a pack of the device's own data folder
  was verified, for as long as the file keeps its length and modification
  time (and is not just written), to spare reading every pack at every sync.
  A removal never relies on that: it reads the pack again, on both sides.
- A device not yet updated copies covered files back: harmless, the next
  updated device files them away again (into its attic).

### Tests

1. A pack holds its files byte for byte and removes nothing; the same files give the same pack.
2. Past days get a pack each; a month gets one pack once its last day is more than 30 days old, merging its day packs — made once, not day after day; a lone file of a day, the day in progress and files younger than `min_age` stay; a pack of several days waits for its month; `last_seq` follows on.
3. A damaged, cut or extended pack is not verified and covers nothing.
4. Files go once the pack is verified on both sides, each in the attic; another device files its copies away; a new device gets the pack only; one more round does nothing.
5. A pack on one side only (a pull) removes nothing.
6. A damaged copy of the pack on the shared side removes nothing anywhere; it is reported once.
7. A store that cannot remove keeps its files; they are not copied back, nor read.
8. Random writes, syncs, packs, damaged and deleted shared files: no device ever stops reading an event it could read.
9. Through a cloud API: the pack travels, covered files are not downloaded, remote ones deleted only when the provider can.
10. A verified pack listing files of another folder covers none of them and removes nothing.

## 19. The read cache

A device MAY keep, in its local folder (never shared), a cache of the
journal's bytes, as an `.xz` file (an addition is one more stream): `yrust-sync-files cache 1\n`, then per file
`F <length> <path>\n<bytes>\n`. A load lists the journal files (names and
lengths only), takes from the cache each file whose path and length match,
reads the others, then appends them to the cache — or rewrites it when it
holds files gone or changed. The cache is only a copy: unreadable or torn, it
is ignored and rewritten; written with a try-lock (`<cache>.lock`), a busy
cache is left for the next load.

## 20. The safe: attic and trace

In the device's local folder (never shared):

- **`attic/<rel>`**: every journal file a sync removes (§18) — from this
  side or from the shared one — written whole and read back *before* the
  removal; another content under a name already kept goes beside it
  (`~hash`). Nothing is ever taken out of it. **Restore** copies its files
  back into the data folder where missing (nothing replaced): the journal
  reads each event once, and the next sync files the covered ones away again.
- **`sync-trace.jsonl`**: one JSON line per file a sync pulled, pushed, kept
  twice (`kept`), removed (`removed`, `removed_there`, with length, hash and
  the covering pack), per pack written (`packed`, then `covered` per file),
  per pack found not verified (`unverified`, once), per sync error (`error`,
  when it changes): `{"ts","via","action","file","len","hash","note"}`, `via`
  = `folder`, `cloud`, `pack`, `restore`. Past 2 MiB it is renamed with its
  date (`sync-trace-<time>.jsonl`) and a new one starts; none is deleted.
  A sync that fails still traces what it copied before failing, and a
  removal is traced as soon as it is made — not at the end of the sync.

An app SHOULD let the user see the trace and restore the attic (a command, a
check).

## 21. Heads: one shared file per month

One file per write is safe, but a sync app handles many small new files
badly: they come late, one by one. Worse, a provider's listing may not show a
**new** file for a long time (measured with Google Drive on Android: more than 13
minutes, until its app opened the folder), while a **change** of a file it
knows came in 26 seconds. A device MAY therefore share its events through
**heads**, one growing file per month, and keep its small files and packs to
itself. (Optional: `Mirror::heads(true)`; every device of the journal MUST
then read heads.)

### Format

- **On the device**: `journal/<device>/head-<YYYYMM>.jsonl`. Plain event
  lines, no manifest: every whole line of the device's own files of that month
  (the month of the file's name, UTC; in a pack, of each file it holds), each
  once, in the order met. The tolerant reader (§3) reads it as any file.
- **On the shared side**: the same bytes compressed, under the same name plus
  `.xz` (the xz format, LZMA2; about 17 times smaller on a real journal). The
  store lists `*.jsonl.xz` too.
- Any other name (`head-202612~<hash>.jsonl`, `head-202612 (1).jsonl`,
  `head-0001.jsonl` of version 0.2) is a plain file.
- **One writer**: only its device adds to a head, and it **only grows**.
- **The next month's head is made in advance**, empty (32 bytes), with the
  current one: every device has weeks to discover it.
- Lines that are not JSON are left out (the file holding them is then not
  held, and travels as before). `last_seq` (§5) reads the device's heads.

**The length tells the content.** A sync only reads a head whose compressed
length changed, and two texts may compress to the same length. The writer
therefore lengthens the file with stream padding (zero bytes, 4 at a time), so
that `length / 4 ≡ text length (mod 1024)` and that it is longer than the
content it replaces. An empty head is left as it is.

A device remembers, in its local state (`sync-heads.json`), the two lengths
(there, compressed; here) at which each head was last the same on both sides:
it is then **in step**, and neither side is read.

A plain file or a pack is **held** when it ends with a line end and each of
its lines is in the heads of its folder.

### The sync, before the other files

For each head on either side (instead of the table of §6), on the
**decompressed** text:

| Case | Another device's head | This device's own |
|---|---|---|
| only there | pulled | pulled |
| only here | pushed (repair) | pushed |
| there extends ours | pulled | pulled |
| ours extends there | pushed, unless changed < 30 s ago (**waiting**) | pushed at once |
| cut short or damaged there | nothing taken; ours pushed as above if it was in step once, or extends what can be read; else **waiting** | ours pushed; after a reinstall, with the lines that can still be read |
| contents differ | theirs taken; ours kept beside (`~<hash>`, **diverged**) if it has a line theirs lacks | theirs, then our lines it lacks |

- The device then adds to its heads the lines of its own files they lack,
  under its journal lock, and pushes them. It does not when one of its heads
  could not be read in this sync.
- A store whose listing may give an old length (a cloud provider's document
  tree: `stale_lengths`) gets the heads of each other device that may still
  grow — from the last month it has — read at every sync.
- On such a store, when the last head known of another device has no next
  one, the listing is old: it is reported (**hidden**), and a client SHOULD
  tell the user to open the folder in the provider's app.
- So is, on such a store and with heads on, another device without any head,
  here nor listed, whose listed small files are less than 60 days old: the
  listing is from before its first head (it still shares what is listed).
- A file here only is **not pushed** when it is held and every head of its
  folder is in step. Otherwise it travels as in §6: a head that cannot be
  written never keeps an event from being shared.

### Filing away what the heads hold

With heads on, after §18, for each held file — its lines looked for again in
the heads read now **on both sides**, and the file kept in the attic first
(§20):

- it is removed from the shared side, **once per device**: a file already in
  this device's attic was put back by a device that needs it, and is left
  alone;
- once gone there, it is removed here — but this device's **own** files are
  its detail: they go only when a verified pack here holds them (§18). Its
  numbered heads of version 0.2 are not: they go.

A store that cannot remove keeps its files, there and here.

### Limits

- A device of a version before 0.3 does not see the `.xz` heads: update them
  all together.
- A cloud API (§17) has no update: heads are left out of it. A device MUST NOT
  use heads on a journal that is also shared through one: events known here
  only by another device's head would not reach it.
- A head is sent whole at each change: some 0.5 MB a month for 10,000 tasks
  changed at the pace of one person.

### Tests

1. Many writes make one shared file (and the next month's); the small ones stay on their device; the other device reads everything; one more sync does nothing and reads nothing.
2. Small files, packs and numbered heads already shared are filed away; own ones here once packed.
3. Each month has its head; the next one is there before it is needed; a past month's is not written again.
4. A reinstalled device goes on with its `seq` and its heads, even if it wrote before seeing them.
5. A head cut, damaged, deleted or overwritten on the shared side is repaired, by any device; nothing is taken from a damaged one.
6. A device without heads and one with do not fight: each file is removed once.
7. A listing with old lengths hides no event; one without a head that must exist is reported.
8. Two texts a little different never have the same compressed length.
9. A cloud API neither gets nor gives heads.
10. Random writes, syncs, packs, reinstalls and faults, one device without heads among them: no event readable on a device goes away, and all of them end everywhere.

## Appendix: the other variant (mutable snapshot)

Sharing a **mutable snapshot** (one data file rewritten by every device)
through the same kind of folder needs much more: a per-record merge (newest
`updated_at` wins), tombstones for deletions ("absence never means
deletion"), a base copy of the last sync to tell additions from deletions, id
collision renumbering, conflict copies merged then put aside. Prefer the
journal: its sync is a plain union of immutable files and needs none of that.

An app whose *working* state is a snapshot can still follow this spec: at each
sync it records its changes since the last one as one new journal file
(against a local base of what it last recorded), copies the files (§6), and
replays the journal into its snapshot when something came in. The snapshot
stays per device and is never shared. ykanban does this with its
`board.json` (see its journal-format.md).
