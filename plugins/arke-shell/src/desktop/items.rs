//! Off-UI-thread Desktop item enumerator (User Desktop + Public Desktop + virtual `This PC` and
//! `Recycle Bin`) and safe background file actions (open, rename with `validate_file_name`, new
//! folder, move to Recycle Bin).

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

/// Hard cap on desktop icons rendered so a cluttered desktop never exhausts RAM.
const MAX_DESKTOP_ITEMS: usize = 500;

/// Kind of item shown on the Arke Desktop Cover grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DesktopItemKind {
    /// Virtual "This PC" entry opening Arke at Home.
    ThisPc,
    /// Virtual "Recycle Bin" entry opening Recycle Bin in Arke / Shell.
    RecycleBin,
    /// Regular filesystem folder on the Desktop.
    Folder,
    /// Regular file or shortcut (`.lnk`) on the Desktop.
    File,
}

/// One desktop entry displayed in the icon grid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DesktopItem {
    /// Stable key used to persist custom `(col, row)` positions in `desktop-layout.json`.
    pub(crate) id: String,
    /// Display label (strips `.lnk` extension for shortcuts like Windows Desktop).
    pub(crate) name: String,
    /// Real filesystem path (`None` for virtual `This PC` / `Recycle Bin`).
    pub(crate) path: Option<PathBuf>,
    /// Item kind.
    pub(crate) kind: DesktopItemKind,
    /// Short badge text (`PC`, `BIN`, `DIR`, or uppercase extension).
    pub(crate) badge: String,
}

/// Resolves the current user's Desktop directory.
#[must_use]
pub(crate) fn user_desktop_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(|p| PathBuf::from(p).join("Desktop"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|p| PathBuf::from(p).join("Desktop"))
    }
}

/// Enumerates virtual system icons + User Desktop + Public Desktop items off the UI thread.
#[must_use]
pub(crate) fn load_desktop_items() -> Vec<DesktopItem> {
    let mut items = vec![
        DesktopItem {
            id: "virtual:this-pc".to_owned(),
            name: "This PC".to_owned(),
            path: None,
            kind: DesktopItemKind::ThisPc,
            badge: "PC".to_owned(),
        },
        DesktopItem {
            id: "virtual:recycle-bin".to_owned(),
            name: "Recycle Bin".to_owned(),
            path: None,
            kind: DesktopItemKind::RecycleBin,
            badge: "BIN".to_owned(),
        },
    ];

    let mut seen_names: BTreeSet<String> = BTreeSet::new();
    let mut dirs = Vec::new();
    if let Some(user_dir) = user_desktop_dir() {
        dirs.push(user_dir);
    }
    #[cfg(windows)]
    if let Some(public) = std::env::var_os("PUBLIC").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(public).join("Desktop"));
    }

    for dir in dirs {
        collect_dir(&dir, &mut seen_names, &mut items);
    }
    items
}

fn collect_dir(dir: &Path, seen: &mut BTreeSet<String>, out: &mut Vec<DesktopItem>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort_by_key(|p| {
        p.file_name()
            .map_or_default(|n| n.to_string_lossy().to_lowercase())
    });

    for path in paths {
        if out.len() >= MAX_DESKTOP_ITEMS {
            break;
        }
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if fname.eq_ignore_ascii_case("desktop.ini") || fname.starts_with('.') {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let is_dir = meta.is_dir();
        let (display_name, badge) = if is_dir {
            (fname.to_owned(), "DIR".to_owned())
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
        {
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(fname)
                .to_owned();
            (stem, "APP".to_owned())
        } else {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("FILE")
                .chars()
                .take(4)
                .collect::<String>()
                .to_uppercase();
            (fname.to_owned(), ext)
        };

        let dedup_key = path.to_string_lossy().to_ascii_lowercase();
        if !seen.insert(dedup_key.clone()) {
            continue;
        }
        out.push(DesktopItem {
            id: format!("path:{dedup_key}"),
            name: display_name,
            path: Some(path),
            kind: if is_dir {
                DesktopItemKind::Folder
            } else {
                DesktopItemKind::File
            },
            badge,
        });
    }
}

/// Opens a desktop item: folders & virtual items open in `arke.exe`, files launch via Shell.
pub(crate) fn open_desktop_item(item: &DesktopItem) {
    match item.kind {
        DesktopItemKind::ThisPc => crate::launcher::launch::launch_arke_files(),
        DesktopItemKind::RecycleBin => {
            if let Some(arke) = crate::host::find_arke_exe() {
                crate::launcher::launch::launch_target_async(
                    arke.to_string_lossy().into_owned(),
                    "shell:RecycleBinFolder".to_owned(),
                    false,
                );
            } else {
                crate::launcher::launch::launch_target_async(
                    "shell:RecycleBinFolder".to_owned(),
                    String::new(),
                    false,
                );
            }
        }
        DesktopItemKind::Folder => {
            if let Some(path) = &item.path {
                if let Some(arke) = crate::host::find_arke_exe() {
                    crate::launcher::launch::launch_target_async(
                        arke.to_string_lossy().into_owned(),
                        format!("\"{}\"", path.display()),
                        false,
                    );
                } else {
                    crate::launcher::launch::launch_target_async(
                        path.to_string_lossy().into_owned(),
                        String::new(),
                        false,
                    );
                }
            }
        }
        DesktopItemKind::File => {
            if let Some(path) = &item.path {
                crate::launcher::launch::launch_target_async(
                    path.to_string_lossy().into_owned(),
                    String::new(),
                    false,
                );
            }
        }
    }
}

/// Renames a real desktop file or folder after validating `new_name` via `arke_core::path::validate_file_name`.
pub(crate) fn rename_desktop_item(old_path: &Path, new_name: &str) -> io::Result<PathBuf> {
    let trimmed = new_name.trim();
    if let Err(err) = arke_core::path::validate_file_name(trimmed) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{err:?}"),
        ));
    }
    let parent = old_path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "item has no parent folder"))?;
    let target = parent.join(trimmed);
    if target.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "an item with that name already exists",
        ));
    }
    std::fs::rename(old_path, &target)?;
    Ok(target)
}

/// Creates a unique `"New Folder"` inside the user's Desktop directory.
pub(crate) fn create_new_desktop_folder(desktop_dir: &Path) -> io::Result<PathBuf> {
    for n in 1..=999u32 {
        let name = if n == 1 {
            "New Folder".to_owned()
        } else {
            format!("New Folder ({n})")
        };
        let candidate = desktop_dir.join(name);
        if !candidate.exists() {
            std::fs::create_dir(&candidate)?;
            return Ok(candidate);
        }
    }
    Err(io::Error::other("too many New Folder entries on Desktop"))
}

/// Moves `paths` to the Windows Recycle Bin (using `arke-platform`'s fast recycler) or deletes
/// cleanly in isolated tests.
pub(crate) fn recycle_desktop_items(paths: &[PathBuf]) -> io::Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        let op = arke_platform::types::FileOp::Delete {
            paths: paths.to_vec(),
            recycle: true,
        };
        arke_platform::windows::fileops::perform(&op, None, false)
            .map(|_| ())
            .map_err(|e| io::Error::other(e.to_string()))
    }
    #[cfg(not(windows))]
    {
        for p in paths {
            if p.is_dir() {
                let _ = std::fs::remove_dir_all(p);
            } else {
                let _ = std::fs::remove_file(p);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_validates_file_names_and_new_folder_increments() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = create_new_desktop_folder(dir.path()).unwrap();
        let f2 = create_new_desktop_folder(dir.path()).unwrap();
        assert_eq!(f1.file_name().unwrap(), "New Folder");
        assert_eq!(f2.file_name().unwrap(), "New Folder (2)");

        assert!(rename_desktop_item(&f1, "../escape").is_err());
        assert!(rename_desktop_item(&f1, "CON").is_err());
        let renamed = rename_desktop_item(&f1, "Projects").unwrap();
        assert_eq!(renamed.file_name().unwrap(), "Projects");
        assert!(renamed.is_dir());
    }
}
