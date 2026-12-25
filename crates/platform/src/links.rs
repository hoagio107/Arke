// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Cross-platform facade for NTFS links (Hard Link, Junction, Symbolic Link) and custom folder
//! icons (`desktop.ini`).

use std::io;
use std::path::Path;

/// Kind of link created by "Paste special".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkKind {
    /// Hard link to a file on the same volume (no admin needed).
    HardLink,
    /// NTFS directory junction (Windows only, no admin needed).
    Junction,
    /// Symbolic link (file or folder).
    Symlink,
}

/// Creates a hard link at `link` pointing to `target`.
pub fn create_hard_link(link: &Path, target: &Path) -> io::Result<()> {
    std::fs::hard_link(target, link)
}

/// Creates a symbolic link at `link` pointing to `target`.
pub fn create_symlink(link: &Path, target: &Path, is_dir: bool) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::links::create_symlink(link, target, is_dir)
    }
    #[cfg(unix)]
    {
        let _ = is_dir;
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (link, target, is_dir);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "symlinks unsupported on this platform",
        ))
    }
}

/// Creates a directory junction at `link` pointing to directory `target`.
pub fn create_junction(link: &Path, target: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::links::create_junction(link, target)
    }
    #[cfg(not(windows))]
    {
        let _ = (link, target);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "directory junctions are Windows-only",
        ))
    }
}

/// Reads the custom folder icon resource configured for `dir`, if any.
#[must_use]
pub fn read_folder_icon(dir: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        crate::windows::links::read_folder_icon(dir)
    }
    #[cfg(not(windows))]
    {
        let _ = dir;
        None
    }
}

/// Sets a custom icon for folder `dir`.
pub fn set_folder_icon(dir: &Path, icon_path: &Path, icon_index: i32) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::links::set_folder_icon(dir, icon_path, icon_index)
    }
    #[cfg(not(windows))]
    {
        let _ = (dir, icon_path, icon_index);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "folder icon customization is Windows-only",
        ))
    }
}

/// Removes any custom folder icon from `dir`.
pub fn clear_folder_icon(dir: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::windows::links::clear_folder_icon(dir)
    }
    #[cfg(not(windows))]
    {
        let _ = dir;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "folder icon customization is Windows-only",
        ))
    }
}
