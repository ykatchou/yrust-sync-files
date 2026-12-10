//! Setting the shared folder on a computer (§10): the path rules, the sync
//! apps' folders found, a short label, the system's folder dialog.

use std::fmt;
use std::path::{Path, PathBuf};

/// `~/…` expanded; `None` when empty.
pub fn expand(path: &str) -> Option<PathBuf> {
    let p = path.trim();
    if p.is_empty() {
        return None;
    }
    Some(match (p.strip_prefix("~/"), std::env::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ if p == "~" => std::env::home_dir().unwrap_or_else(|| PathBuf::from(p)),
        _ => PathBuf::from(p),
    })
}

/// Why a folder cannot be the shared folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FolderError {
    /// Not a whole path (as typed).
    Relative(String),
    /// Inside one of the device's own folders, or holding it.
    Overlap {
        folder: PathBuf,
        own: PathBuf,
    },
    /// Neither it nor its parent exists (the sync app's folder is not there).
    Missing(PathBuf),
    Io(String),
}

impl fmt::Display for FolderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FolderError::Relative(raw) => write!(f, "give the whole path of the folder: {raw}"),
            FolderError::Overlap { folder, own } => {
                write!(
                    f,
                    "the sync folder {} cannot be in {}, nor hold it",
                    folder.display(),
                    own.display()
                )
            }
            FolderError::Missing(p) => write!(
                f,
                "folder not found: {} (is the sync app running?)",
                p.display()
            ),
            FolderError::Io(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for FolderError {}

/// The shared folder `raw` names, checked (§10): absolute (`~/` expanded),
/// neither inside nor holding any of `own` (the data folder, the local
/// folder; resolved paths, also of a folder not made yet), created only
/// when its parent exists (the sync app's folder is there).
pub fn usable_folder(raw: &str, own: &[&Path]) -> Result<PathBuf, FolderError> {
    let folder = expand(raw).unwrap_or_default();
    if !folder.is_absolute() {
        return Err(FolderError::Relative(raw.trim().to_string()));
    }
    for o in own {
        let (f, o2) = (canon(&folder), canon(o));
        if f.starts_with(&o2) || o2.starts_with(&f) {
            return Err(FolderError::Overlap {
                folder: folder.clone(),
                own: o.to_path_buf(),
            });
        }
    }
    if !folder.is_dir() {
        match folder.parent() {
            Some(parent) if parent.is_dir() => std::fs::create_dir(&folder)
                .map_err(|e| FolderError::Io(format!("{}: {e}", folder.display())))?,
            _ => return Err(FolderError::Missing(folder)),
        }
    }
    Ok(folder)
}

/// `p` with links resolved, also when it does not exist yet (its nearest
/// existing parent is resolved: `/var` → `/private/var` on macOS).
pub fn canon(p: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = p;
    loop {
        if let Ok(c) = cur.canonicalize() {
            return rest
                .iter()
                .rev()
                .fold(c, |acc: PathBuf, part| acc.join(part));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                cur = parent;
            }
            _ => return p.to_path_buf(),
        }
    }
}

/// Whether a folder lies in a sync app's folder (a data folder should not:
/// a sync app is no place for the main copy, its locks and history).
pub fn in_cloud(p: &Path) -> bool {
    let s = p.display().to_string();
    [
        "/Library/CloudStorage/",
        "/Library/Mobile Documents/",
        "/Google Drive/",
        "/Dropbox/",
        "/OneDrive",
    ]
    .iter()
    .any(|m| s.contains(m))
}

/// Folders of sync apps found on this computer: (name, suggested folder
/// `<sync app folder>/<app>`). Old, unmounted copies are skipped.
pub fn cloud_folders(app: &str) -> Vec<(String, PathBuf)> {
    match std::env::home_dir() {
        Some(home) => cloud_folders_in(&home, app),
        None => Vec::new(),
    }
}

/// [`cloud_folders`] under a given home folder.
pub fn cloud_folders_in(home: &Path, app: &str) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    if let Ok(entries) = std::fs::read_dir(home.join("Library/CloudStorage")) {
        let mut entries: Vec<PathBuf> = entries.filter_map(|e| e.ok()).map(|e| e.path()).collect();
        entries.sort();
        for p in entries {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            // "GoogleDrive-me@x.com (30-03-2026 14:04)": an old, unmounted copy.
            if name.ends_with(')') {
                continue;
            }
            if let Some(account) = name.strip_prefix("GoogleDrive-") {
                if let Some(d) = ["My Drive", "Mon Drive"]
                    .iter()
                    .map(|d| p.join(d))
                    .find(|d| d.is_dir())
                {
                    found.push((format!("Google Drive ({account})"), d.join(app)));
                }
            } else if name.starts_with("Dropbox") {
                found.push(("Dropbox".into(), p.join(app)));
            } else if name.starts_with("OneDrive") {
                found.push(("OneDrive".into(), p.join(app)));
            }
        }
    }
    let icloud = home.join("Library/Mobile Documents/com~apple~CloudDocs");
    if icloud.is_dir() {
        found.push(("iCloud Drive".into(), icloud.join(app)));
    }
    for (name, dir) in [("Google Drive", "Google Drive"), ("Dropbox", "Dropbox")] {
        if home.join(dir).is_dir() && !found.iter().any(|(n, _)| n.starts_with(name)) {
            found.push((name.into(), home.join(dir).join(app)));
        }
    }
    found
}

/// A folder as a status bar shows it: under a sync app, its name and the
/// rest of the path ("Google Drive/yvino"); a phone's storage as "Phone/…";
/// else with `~`.
pub fn short_label(folder: &Path) -> String {
    short_label_in(std::env::home_dir().as_deref(), folder)
}

/// [`short_label`] with a given home folder (`None`: none known).
pub fn short_label_in(home: Option<&Path>, folder: &Path) -> String {
    let text = folder.display().to_string();
    if let Some(home) = home {
        if let Ok(rest) = folder.strip_prefix(home.join("Library/CloudStorage")) {
            let mut parts = rest
                .components()
                .map(|c| c.as_os_str().to_string_lossy().to_string());
            let app = parts.next().unwrap_or_default();
            let mut rest: Vec<String> = parts.collect();
            let app = if app.starts_with("GoogleDrive-") {
                if rest
                    .first()
                    .is_some_and(|r| r == "My Drive" || r == "Mon Drive")
                {
                    rest.remove(0);
                }
                "Google Drive".to_string()
            } else {
                app.split('-').next().unwrap_or(&app).to_string()
            };
            return std::iter::once(app)
                .chain(rest)
                .collect::<Vec<_>>()
                .join("/");
        }
        if let Ok(rest) =
            folder.strip_prefix(home.join("Library/Mobile Documents/com~apple~CloudDocs"))
        {
            return format!("iCloud Drive/{}", rest.display())
                .trim_end_matches('/')
                .to_string();
        }
        if let Some(rest) = text.strip_prefix(&home.display().to_string()) {
            return format!("~{rest}");
        }
    }
    if let Some(rest) = text.strip_prefix("/storage/emulated/0/") {
        return format!("Phone/{rest}");
    }
    text
}

/// Ask for a folder with the system's dialog (macOS: Finder's; Linux:
/// zenity), `prompt` as its title. `Ok(None)`: cancelled. Blocking: run it
/// off the UI thread. `Err`: no dialog here (type the path instead).
pub fn pick_folder(prompt: &str) -> Result<Option<String>, String> {
    let prompt = prompt.replace('"', "'");
    let output = if cfg!(target_os = "macos") {
        std::process::Command::new("osascript")
            .args([
                "-e",
                &format!("POSIX path of (choose folder with prompt \"{prompt}\")"),
            ])
            .output()
    } else {
        std::process::Command::new("zenity")
            .args([
                "--file-selection",
                "--directory",
                &format!("--title={prompt}"),
            ])
            .output()
    };
    match output {
        Ok(o) if o.status.success() => {
            let p = String::from_utf8_lossy(&o.stdout)
                .trim()
                .trim_end_matches('/')
                .to_string();
            Ok((!p.is_empty()).then_some(p))
        }
        Ok(_) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}
