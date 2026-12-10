//! Setting the shared folder (§10): path rules, sync apps found, labels.

mod common;

use common::tmp;
use std::fs;
use std::path::{Path, PathBuf};
use sync_files::{
    FolderError, canon, cloud_folders_in, expand, in_cloud, short_label_in, usable_folder,
};

#[test]
fn expand_paths() {
    assert_eq!(expand(""), None);
    assert_eq!(expand("   "), None);
    assert_eq!(expand(" /a/b "), Some(PathBuf::from("/a/b")));
    assert_eq!(expand("rel"), Some(PathBuf::from("rel")));
    if let Some(home) = std::env::home_dir() {
        assert_eq!(expand("~/x/y"), Some(home.join("x/y")));
        assert_eq!(expand("~"), Some(home));
    }
    assert_eq!(
        expand("~other/x"),
        Some(PathBuf::from("~other/x")),
        "another user's home is not expanded"
    );
}

fn own(root: &Path) -> (PathBuf, PathBuf) {
    let (data, local) = (root.join("data"), root.join("local"));
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&local).unwrap();
    (data, local)
}

#[test]
fn relative_paths_are_refused() {
    let root = tmp("rel");
    let (data, local) = own(&root);
    for raw in ["relative/path", "", "  ", "./x"] {
        assert!(
            matches!(
                usable_folder(raw, &[&data, &local]),
                Err(FolderError::Relative(_))
            ),
            "{raw:?}"
        );
    }
}

#[test]
fn own_folders_are_refused_inside_and_around() {
    let root = tmp("overlap");
    let (data, local) = own(&root);
    let own = [data.as_path(), local.as_path()];
    let text = |p: PathBuf| p.display().to_string();
    match usable_folder(&text(data.join("sub")), &own) {
        Err(FolderError::Overlap { own, .. }) => assert_eq!(own, data),
        other => panic!("{other:?}"),
    }
    assert!(
        usable_folder(&text(data.clone()), &own).is_err(),
        "the data folder itself"
    );
    assert!(usable_folder(&text(local.join("sub/deeper")), &own).is_err());
    assert!(
        usable_folder(&text(root.clone()), &own).is_err(),
        "nor holding it"
    );
    assert!(!data.join("sub").exists(), "nothing made when refused");
}

#[cfg(unix)]
#[test]
fn links_are_resolved() {
    let root = tmp("links");
    let (data, local) = own(&root);
    let link = root.join("link");
    std::os::unix::fs::symlink(&data, &link).unwrap();
    assert!(matches!(
        usable_folder(&link.join("x").display().to_string(), &[&data, &local]),
        Err(FolderError::Overlap { .. })
    ));
    // The own folder given through a link, not made yet.
    let elsewhere = root.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&elsewhere, &alias).unwrap();
    assert!(
        usable_folder(
            &elsewhere.join("new").display().to_string(),
            &[&alias.join("new")]
        )
        .is_err()
    );
}

#[test]
fn made_only_when_its_parent_is_there() {
    let root = tmp("made");
    let (data, local) = own(&root);
    let own = [data.as_path(), local.as_path()];
    let missing = root.join("no/such");
    assert_eq!(
        usable_folder(&missing.display().to_string(), &own),
        Err(FolderError::Missing(missing.clone()))
    );
    assert!(!root.join("no").exists());
    let made = usable_folder(&root.join("drive").display().to_string(), &own).unwrap();
    assert!(made.is_dir());
    // An existing folder is taken as it is.
    assert_eq!(
        usable_folder(&made.display().to_string(), &own).unwrap(),
        made
    );
}

#[test]
fn canon_resolves_what_exists() {
    let root = tmp("canon");
    let real = root.canonicalize().unwrap();
    assert_eq!(canon(&root.join("not/made/yet")), real.join("not/made/yet"));
    assert_eq!(canon(&root), real);
    assert_eq!(canon(Path::new("relative/x")), real_relative("relative/x"));
}

/// A relative path is resolved against the current folder when its first part exists, else kept.
fn real_relative(p: &str) -> PathBuf {
    match Path::new(p).canonicalize() {
        Ok(c) => c,
        Err(_) => PathBuf::from(p),
    }
}

#[test]
fn cloud_detection() {
    for p in [
        "/Users/x/Library/CloudStorage/GoogleDrive-x/My Drive/app",
        "/Users/x/Library/CloudStorage/Dropbox/app",
        "/Users/x/Library/Mobile Documents/com~apple~CloudDocs/app",
        "/home/x/Google Drive/app",
        "/home/x/Dropbox/app",
        "/home/x/OneDrive - Work/app",
    ] {
        assert!(in_cloud(Path::new(p)), "{p}");
    }
    for p in [
        "/Users/x/.app",
        "/home/x/Documents/app",
        "/Users/x/Library/Application Support/app",
    ] {
        assert!(!in_cloud(Path::new(p)), "{p}");
    }
}

#[test]
fn sync_apps_found_in_a_home() {
    let home = tmp("home");
    let cs = home.join("Library/CloudStorage");
    fs::create_dir_all(cs.join("GoogleDrive-me@x.com/Mon Drive")).unwrap();
    fs::create_dir_all(cs.join("GoogleDrive-me@x.com (30-03-2026 14:04)/My Drive")).unwrap();
    fs::create_dir_all(cs.join("GoogleDrive-nodrive@x.com")).unwrap();
    fs::create_dir_all(cs.join("Dropbox")).unwrap();
    fs::create_dir_all(cs.join("OneDrive-Personal")).unwrap();
    fs::create_dir_all(cs.join("Box-Box")).unwrap();
    fs::create_dir_all(home.join("Library/Mobile Documents/com~apple~CloudDocs")).unwrap();
    fs::create_dir_all(home.join("Dropbox")).unwrap();
    fs::create_dir_all(home.join("Google Drive")).unwrap();
    let found = cloud_folders_in(&home, "app");
    let names: Vec<&str> = found.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "Dropbox",
            "Google Drive (me@x.com)",
            "OneDrive",
            "iCloud Drive"
        ]
    );
    assert_eq!(found[1].1, cs.join("GoogleDrive-me@x.com/Mon Drive/app"));
    assert_eq!(
        found[3].1,
        home.join("Library/Mobile Documents/com~apple~CloudDocs/app")
    );
}

#[test]
fn older_sync_app_folders_when_nothing_else() {
    let home = tmp("oldhome");
    fs::create_dir_all(home.join("Dropbox")).unwrap();
    fs::create_dir_all(home.join("Google Drive")).unwrap();
    let found = cloud_folders_in(&home, "app");
    assert_eq!(
        found,
        vec![
            ("Google Drive".into(), home.join("Google Drive/app")),
            ("Dropbox".into(), home.join("Dropbox/app"))
        ]
    );
    assert!(cloud_folders_in(&tmp("emptyhome"), "app").is_empty());
}

#[test]
fn short_labels() {
    let home = Path::new("/Users/me");
    let label = |p: &str| short_label_in(Some(home), Path::new(p));
    assert_eq!(
        label("/Users/me/Library/CloudStorage/GoogleDrive-me@x.com/My Drive/app"),
        "Google Drive/app"
    );
    assert_eq!(
        label("/Users/me/Library/CloudStorage/GoogleDrive-me@x.com/Mon Drive/sub/app"),
        "Google Drive/sub/app"
    );
    assert_eq!(
        label("/Users/me/Library/CloudStorage/GoogleDrive-me@x.com/Shared drives/t/app"),
        "Google Drive/Shared drives/t/app"
    );
    assert_eq!(
        label("/Users/me/Library/CloudStorage/OneDrive-Personal/app"),
        "OneDrive/app"
    );
    assert_eq!(
        label("/Users/me/Library/CloudStorage/Dropbox/app"),
        "Dropbox/app"
    );
    assert_eq!(
        label("/Users/me/Library/Mobile Documents/com~apple~CloudDocs/app"),
        "iCloud Drive/app"
    );
    assert_eq!(
        label("/Users/me/Library/Mobile Documents/com~apple~CloudDocs"),
        "iCloud Drive"
    );
    assert_eq!(label("/Users/me/sync/app"), "~/sync/app");
    assert_eq!(
        label("/storage/emulated/0/Autosync/app"),
        "Phone/Autosync/app"
    );
    assert_eq!(label("/mnt/nas/app"), "/mnt/nas/app");
    assert_eq!(
        short_label_in(None, Path::new("/Users/me/x")),
        "/Users/me/x"
    );
}
