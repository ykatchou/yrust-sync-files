//! Share an app's data between devices **without a server**, as an
//! append-only journal of immutable files (`journal/<device>/<file>.jsonl`)
//! replicated whole on every device: the mechanism of `docs/sync-spec.md`,
//! shared by yvino and ykanban.
//!
//! - [`Mirror`]: the sync of a data folder with a shared side (§6) — a
//!   folder a sync app keeps ([`FsShared`]: Google Drive for desktop,
//!   Dropbox, iCloud Drive, OneDrive, Syncthing), or any [`Shared`] store
//!   (an Android document tree);
//! - [`remote`]: the same through a cloud API (§17), the provider being the
//!   app's [`Remote`];
//! - [`folder`]: setting the shared folder (§10);
//! - [`files`]: journal files, crash-safe writes, kept-copy names;
//!   [`DirLock`]: one writer at a time per device.
//!
//! - [`Journal`]: an app's journal written and read (batches, `seq`, the
//!   tolerant reader, the local [`cache`]), and its [`pack`]s;
//! - [`Safe`]: the device's attic and trace (§20).
//!
//! Nothing is ever lost: a file is never replaced by content that does not
//! extend it, two contents under one name are both kept, the shared folder
//! is never created by a sync, and the only removal is of a file a pack
//! verified on both sides holds byte for byte (or the device's [`head`]s,
//! line by line, on both sides), kept in the attic first. Errors are [`Error`]s, in English; an
//! app gives its own texts with [`Mirror::messages`].

pub mod cache;
pub mod error;
pub mod files;
pub mod folder;
pub mod head;
pub mod journal;
pub mod lock;
pub mod mirror;
pub mod pack;
pub mod remote;
pub mod safe;
pub mod shared;

pub use error::{Error, Result};
pub use files::{beside, hash64, journal_files, short_hash, write_atomic, write_atomic_in};
pub use folder::{
    FolderError, canon, cloud_folders, cloud_folders_in, expand, in_cloud, pick_folder,
    short_label, short_label_in, usable_folder,
};
pub use journal::{Issue, Journal, Policy, Read};
pub use lock::DirLock;
pub use mirror::{Compare, Mirror, Own, POLL_EVERY, Report, Status};
pub use remote::{Change, Remote, RemoteFile, RemoteList, safe_rel, sync_remote};
pub use safe::{Safe, Trace};
pub use shared::{FsShared, Shared};
