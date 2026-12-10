//! What can go wrong in a sync. The texts here are English; an app shows its
//! own (`Mirror::messages`, or by matching the variants).

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The shared side is not there (a sync app not running, a drive not
    /// mounted, a document tree no longer granted): never created by a sync.
    Missing(String),
    /// An upload whose size, as the remote store reports it, is not the one sent.
    ShortUpload(String),
    /// Anything else (I/O, a provider's error), as text.
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Missing(folder) => write!(
                f,
                "sync folder not found: {folder} (is the sync app running?)"
            ),
            Error::ShortUpload(rel) => write!(f, "upload cut short: {rel}"),
            Error::Other(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for Error {}

impl From<String> for Error {
    fn from(s: String) -> Self {
        Error::Other(s)
    }
}

impl From<&str> for Error {
    fn from(s: &str) -> Self {
        Error::Other(s.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// How many files in a row may fail before a sync gives up: the shared side
/// is likely gone, and each further try may cost a timeout.
pub(crate) const FAILS_IN_A_ROW: usize = 3;

/// The files a sync could not handle (§6, §9): each one is skipped and the
/// sync goes on — one bad file must not keep the others from travelling —
/// until [`FAILS_IN_A_ROW`] fail one after the other. The sync then ends as
/// failed, with the first error; the next one tries them again.
#[derive(Default)]
pub(crate) struct Fails {
    first: Option<Error>,
    row: usize,
    files: std::collections::BTreeSet<std::path::PathBuf>,
}

impl Fails {
    /// What handling the file `rel` gave: its value, or `None` when it
    /// failed and the sync goes on. `Err`: too many failed in a row, the
    /// sync stops.
    pub(crate) fn file<T>(&mut self, rel: &std::path::Path, done: Result<T>) -> Result<Option<T>> {
        match done {
            Ok(t) => {
                self.row = 0;
                Ok(Some(t))
            }
            Err(e) => {
                self.row += 1;
                self.files.insert(rel.to_path_buf());
                let first = self.first.get_or_insert(e);
                if self.row >= FAILS_IN_A_ROW {
                    Err(first.clone())
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// `rel` failed already in this sync: not tried again.
    pub(crate) fn failed(&self, rel: &std::path::Path) -> bool {
        self.files.contains(rel)
    }

    /// The sync's result: the first error, if a file failed.
    pub(crate) fn end(self) -> Result<()> {
        self.first.map_or(Ok(()), Err)
    }
}
