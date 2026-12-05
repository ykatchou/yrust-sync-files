//! The errors' texts and conversions.

use std::path::PathBuf;
use sync_files::{Error, FolderError};

#[test]
fn texts() {
    assert_eq!(
        Error::Missing("/x/drive".into()).to_string(),
        "sync folder not found: /x/drive (is the sync app running?)"
    );
    assert_eq!(
        Error::ShortUpload("journal/a/x.jsonl".into()).to_string(),
        "upload cut short: journal/a/x.jsonl"
    );
    assert_eq!(Error::Other("boom".into()).to_string(), "boom");
}

#[test]
fn conversions() {
    assert_eq!(Error::from("a"), Error::Other("a".into()));
    assert_eq!(Error::from(String::from("b")), Error::Other("b".into()));
    let e: Box<dyn std::error::Error> = Box::new(Error::Other("c".into()));
    assert_eq!(e.to_string(), "c");
    let q = || -> sync_files::Result<()> {
        Err::<(), _>("d")?;
        Ok(())
    };
    assert_eq!(q(), Err(Error::Other("d".into())));
}

#[test]
fn folder_error_texts() {
    assert!(
        FolderError::Relative("x".into())
            .to_string()
            .contains("whole path")
    );
    let o = FolderError::Overlap {
        folder: PathBuf::from("/a/b"),
        own: PathBuf::from("/a"),
    };
    assert!(o.to_string().contains("/a/b") && o.to_string().contains("cannot be in /a"));
    assert!(
        FolderError::Missing(PathBuf::from("/m"))
            .to_string()
            .contains("not found: /m")
    );
    assert_eq!(FolderError::Io("io".into()).to_string(), "io");
}
