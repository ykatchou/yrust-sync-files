# yrust-sync-files

Share an app's data between devices **without a server**: an append-only
journal of immutable files (`journal/<device>/<file>.jsonl`), each device
keeping a whole copy, exchanged through

- a folder a sync app keeps up to date — Google Drive for desktop, Dropbox,
  iCloud Drive, OneDrive, Syncthing (`Mirror::new`);
- any store with the same few operations — on Android, a folder of Google
  Drive or Dropbox picked in the system's picker (`Mirror::with_shared` and
  the `Shared` trait);
- or a cloud API whose files have ids (`remote::sync_remote` and the
  `Remote` trait; the provider — HTTP, sign-in — is the app's).

Nothing is ever deleted, a file is never replaced by content that does not
extend it, two contents under one name are both kept (`<stem>~<hash>.jsonl`),
the shared folder is never created by a sync, and a sync error never fails
a change. The whole mechanism, for any language: [docs/sync-spec.md](docs/sync-spec.md).

Used by [yvino](../yvino.git) (wine cellar) and [ykanban](../ykanban.git)
(kanban board); the spec file is the same in the three repositories.

```rust
use sync_files::{Mirror, Own};

let mirror = Mirror::new("/Users/me/Library/CloudStorage/GoogleDrive-me/My Drive/app", "/Users/me/.app")
    .state_dir("/Users/me/Library/Application Support/app")    // sync.json, sync.lock
    .own(Own::new("mac-x1y2", "/Users/me/Library/Application Support/app", "journal.lock"))
    .messages(|e| e.to_string());                                // the app's texts
let report = mirror.sync()?;          // copies both ways, records the status
let status = mirror.status();         // last sync, error, counts
```

The app writes its own journal files (one new file per write, under its
journal lock); the crate copies them. `folder::usable_folder`,
`cloud_folders`, `short_label` and `pick_folder` help setting the folder;
`files::write_atomic` and `DirLock` are the crash-safe primitives.

```bash
cargo test     # the tests every implementation should have (spec §16, §17)
```
