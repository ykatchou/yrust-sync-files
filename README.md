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

- **Nothing is ever deleted.** A sync only copies; a file lost on one side
  comes back from any other copy.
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
yrust-sync-files = { git = "https://github.com/ykatchou/yrust-sync-files", tag = "v0.1.0" }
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

To set the folder: `usable_folder` checks a typed path (it must be absolute,
must not overlap the app's own folders, and its parent must exist);
`cloud_folders` lists the sync apps found on this computer; `short_label`
gives a short name for a status bar; `pick_folder` opens the system's folder
dialog.

### Through another store

Implement `Shared` (`describe`, `reachable`, `files`, `read`, `write`,
`exists`, `fresh`) and pass it to `Mirror::with_shared(Arc::new(store), data)`.

### Through a cloud API

Implement `Remote` (`start_token`, `list_all`, `changes`, `read`, `create`;
never update nor delete). Keep a `RemoteList` in the app's state file
(`#[serde(flatten)]`), then call
`sync_remote(data, Some(&own), &mut remote, &mut list, push)`. A sync with
nothing new costs one request and reads nothing.

### The app's side

The app writes its own journal files: one new file per write, in
`journal/<device>/`, with `write_atomic`, under its journal lock (`DirLock`).
The crate copies the files; it never parses them.

## Develop

```bash
just              # the recipes
just test         # every test (cargo test)
just t mirror     # one test file: files, lock, folder, error, mirror, remote, chaos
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
| `mirror.rs` | meeting and converging, idempotence, a missing folder, repairs, fresh and longer copies, diverging contents, pull and pull_own, the journal lock, status, concurrency, store faults (unreachable, offline, refused or cut writes) |
| `remote.rs` | ids compared once, incremental listing and daily full listing, wiped or trashed files, diverging contents, unsafe names, empty remote files, failed or short uploads, state round trip |
| `chaos.rs` | seeded random scenarios through a folder, a faulty store and a faulty cloud: invariants checked after every step, then convergence |

`chaos.rs` checks, after every step, that every copy anywhere is a prefix of
what its writer wrote and that no device's file ever shrinks or disappears.
Once the faults stop, a few syncs must bring every side to the same whole
files. A failure names its seed: `just chaos-seed <seed>` replays it.
`CHAOS_SEEDS` and `CHAOS_STEPS` set the size of a run; CI runs 500 seeds of
400 steps every week.

A change to the behaviour goes first to `docs/sync-spec.md` (then
`just spec-sync`), and then to the Dart port in yvino
(`mobile/lib/core/mirror.dart`, `remote.dart`).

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
