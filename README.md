# yrust-sync-files

Share an app's data between devices **without a server**. The data is an
append-only journal of immutable files (`journal/<device>/<file>.jsonl`).
Every device keeps a whole copy, and the copies are exchanged through one of
three routes:

- **a folder that a sync app keeps up to date** — Google Drive for desktop,
  Dropbox, iCloud Drive, OneDrive, Syncthing (`Mirror::new`);
- **any store with the same few operations** — on Android, a Google Drive or
  Dropbox folder picked in the system's picker (`Mirror::with_shared` and the
  `Shared` trait);
- **a cloud API whose files have ids** (`sync_remote` and the `Remote` trait;
  the provider itself — HTTP, sign-in — belongs to the app).

The whole mechanism is written down for any language in
[docs/sync-spec.md](docs/sync-spec.md). yvino (wine cellar, with a Dart port
on Android) and ykanban (kanban board) use it, and the spec file is the same
in all three repositories (`just spec-sync`, `just spec-check`).

## Guarantees

- **No sync, however bad, can lose an event.** A sync copies; a file lost
  on one side comes back from any other copy. The only removal is of a file
  a **pack** holds byte for byte, once that pack is verified (whole, every
  file it lists found in it by hash) on *both* sides — and after the file is
  kept, checked, in the device's **attic**, from where `Safe::restore` puts
  everything back.
- **Everything is traced**: each file a sync pulled, pushed, kept twice or
  removed, each pack written, each damaged pack met, each sync error — with
  its length and hash — in the device's `sync-trace.jsonl`.
- **Loading stays fast**: past days go into packs — one a day, then one a
  month once the month has been over for 30 days — so the number of files
  stops growing, and a local read cache spares opening each one.
- **Few files to sync, if the app wants** (`Mirror::heads(true)`): a device's
  events go through one file per month that only grows, compressed (`.xz`),
  instead of one per write, which sync apps handle badly. The small files stay on the device.
- **One bad file does not stop the rest**: a file that cannot be read or
  written is skipped, the others still travel, and the sync is reported
  failed until that file gets through (three failures in a row stop a sync:
  the shared side is likely gone).
- **Nothing shrinks.** A copy is replaced only by a longer one that starts
  with it. A sync app's partial download is completed later; a shorter copy
  in the shared folder that changed less than 30 s ago is left alone, because
  the sync app may still be writing it.
- **Two contents under one name are both kept**, on both sides, as
  `<stem>~<hash>.jsonl` (FNV-1a, the same in every implementation). Each
  original stays as it is, and the app reads each event once, by its id.
- **The shared folder is never created by a sync.** If the sync app is not
  running, the sync reports an error; it does not make a plain local folder
  in the sync app's place. The device's own data folder is created when
  missing.
- **Writes are crash-safe**: a temporary name unique to each write, fsync, a
  length check, then a rename.
- **A sync error never fails a change.** The error is recorded in the
  status, and the next sync catches up.
- **One writer at a time per device**: a lock in the device's own folder,
  never in the shared one. A file brought into the device's own journal
  folder is written under the app's journal lock, so `seq` stays right after
  a reinstall.

## Use

```toml
[dependencies]
yrust-sync-files = { git = "https://github.com/ykatchou/yrust-sync-files", tag = "v0.3.0" }
# or, next to the app's checkout:
yrust-sync-files = { path = "../yrust-sync-files.git" }
```

### Through a folder

```rust
use sync_files::{Mirror, Own};

let local = "/Users/me/Library/Application Support/app";
let mirror = Mirror::new("/Users/me/Library/CloudStorage/GoogleDrive-me/My Drive/app", "/Users/me/.app")
    .state_dir(local)                                 // sync.json, sync.lock
    .own(Own::new("mac-x1y2", local, "journal.lock")) // this device's folder and journal lock
    .messages(|e| e.to_string());                     // the app's texts for errors
let report = mirror.sync()?;   // copies both ways and records the status
let status = mirror.status();  // last sync, last error, counts, diverged files
```

- `pull()` only brings files in (before a write).
- `pull_own()` brings in only this device's own files, without waiting and
  without a status, which makes it cheap enough before a write in a GUI.
- `try_sync()` skips when another process of this device is already syncing.
- `compare()` counts the differences without copying.
- `heads(true)` shares this device's events through its heads (spec §21).
  Off by default: the other devices (0.3 and later) read heads whatever their
  setting; `status().hidden` tells when a provider hides a new one. Not
  for a journal that also goes through a cloud API.
- The attic and the trace go into the state folder (`safe(Safe::new(dir))`
  to put them elsewhere); `via("…")` names this sync in the trace.

To set the folder: `usable_folder` checks a typed path (it must be absolute,
must not overlap the app's own folders, and its parent must exist);
`cloud_folders` lists the sync apps found on this computer; `short_label`
gives a short name for a status bar; `pick_folder` opens the system's folder
dialog.

### Through another store

Implement `Shared` (`describe`, `reachable`, `files`, `read`, `write`,
`exists`, `fresh`, and — to let covered files go — `remove` with
`can_remove` returning `true`; without them they stay) and pass it to
`Mirror::with_shared(Arc::new(store), data)`. Return `true` from
`stale_lengths` when the store's listing may be behind (a cloud provider).

### Through a cloud API

Implement `Remote` (`start_token`, `list_all`, `changes`, `read`, `create`;
never update; `can_delete` + `delete` optional). Keep a `RemoteList` in the
app's state file (`#[serde(flatten)]`), then call
`sync_remote(data, Some(&own), &mut remote, &mut list, push, &safe)`. A sync
with nothing new costs one request and reads nothing.

### The journal

```rust
use sync_files::{Journal, Policy, Safe};

let journal = Journal::new("/Users/me/.app", local).cache(format!("{local}/journal.cache"));
// One batch: the first seq and the time are given; the app serializes its events.
journal.append("mac-x1y2", events.len(), |first_seq, ts| Ok((lines(first_seq, ts), ())))?;
let read = journal.read(|e: &MyEvent| e.id.as_str()); // first of each id, issues reported
let changed = journal.signature();                    // cheap: re-read when it changes
journal.pack("mac-x1y2", &Policy::default())?;        // after a sync: past days into packs (1 a day, then 1 a month)
Safe::new(local).restore("/Users/me/.app".as_ref())?; // put the attic back, if ever needed
```

The packs written are traced in the lock's folder (`local` here);
`journal.safe(Safe::new(dir))` puts the trace where the syncs put theirs.

The crate only needs each event's `id` (and `device`/`seq` for files not
named by the crate); what an event means stays the app's.

## Develop

```bash
just              # the recipes
just test         # every test (cargo test)
just t mirror     # one test file: files, lock, folder, error, journal, pack, mirror, head, remote, chaos
just chaos        # long random scenarios, in release (200 seeds × 300 steps)
just chaos-seed 17
just lint         # clippy -D warnings
just ci           # what CI runs: fmt --check, clippy, tests, docs
just apps         # yvino and ykanban still pass (sibling checkouts)
```

The tests are in `tests/`, one file per area, with shared helpers in
`tests/common/` (temporary folders, journal files written the way an app
writes them, an in-memory `Shared` store and an in-memory cloud, both able to
inject faults, and a seeded random generator):

| File | What it covers |
|---|---|
| `files.rs` | listing, hidden and empty files, crash-safe and concurrent writes, the root never created, kept-copy names, FNV test vectors |
| `lock.rs` | one holder at a time, release on drop, threads |
| `folder.rs` | path rules (relative, overlap through links, missing parent), sync apps found in a home folder, labels |
| `error.rs` | the texts of the errors, conversions |
| `journal.rs` | batches and `seq`, device ids, the tolerant reader, the signature, the read cache, concurrent readers and writers |
| `pack.rs` | packs built and verified, one per past day then one per month (made once), covered files removed only once the pack is verified on both sides, a pack covering its own folder only, checks remembered, the attic and its restore, the trace, packs through a cloud API |
| `mirror.rs` | meeting and converging, idempotence, a missing folder, repairs, fresh and longer copies, diverging contents, pull and pull_own, the journal lock, status, concurrency, store faults (unreachable, offline, refused or cut writes), a file that fails skipped while the others travel |
| `head.rs` | heads: one compressed file per month, made in advance, migration, reinstall, repairs, a device without heads beside one with, old or partial listings, random scenarios |
| `remote.rs` | ids compared once, incremental listing and daily full listing, wiped or trashed files, diverging contents, unsafe names, empty remote files, failed or short uploads, downloads cut short, a file that fails skipped, state round trip |
| `chaos.rs` | seeded random scenarios through a folder, a faulty store and a faulty cloud: invariants checked after every step, then convergence |

`chaos.rs` checks, after every step, that every copy anywhere is a prefix of
what its writer wrote and that no device's file ever shrinks or disappears.
Once the faults stop, a few syncs must bring every side to the same whole
files. A failure names its seed: `just chaos-seed <seed>` replays it.
`CHAOS_SEEDS` and `CHAOS_STEPS` set the size of a run; CI runs 500 seeds of
400 steps every week.

A change to the behaviour goes first to `docs/sync-spec.md` (then
`just spec-sync`); the apps get it by updating the crate.

### Known limits

- Copies are compared by length: journal files are immutable, so two
  different contents of the same length under one name are not noticed (see
  `same_length_is_taken_as_the_same_file`).
- On macOS, every write is a full fsync, which slows the tests down. The
  default chaos run is small for that reason.

## Release

`just release 0.2.0` sets the version, runs the tests, commits and tags.
`git push origin v0.2.0` then starts the release workflow: it checks the tag
against the version, tests, packages, and publishes a GitHub release with the
`.crate` file. If the repository has a `CARGO_REGISTRY_TOKEN` secret, it also
publishes to crates.io.

## License

MIT — see [LICENSE](LICENSE).
