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
