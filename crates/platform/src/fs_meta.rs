// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Cross-platform filesystem metadata helpers: cloud placeholders, volume serial numbers, and
//! physical file identity `(device, inode)` for hardlink deduplication.

use std::path::Path;

/// Whether `path` is an online-only cloud placeholder whose data must not be read automatically.
#[must_use]
pub fn is_cloud_placeholder(path: &Path) -> bool {
    #[cfg(windows)]
    {
        crate::windows::fs_meta::is_cloud_placeholder(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Volume serial number for `root` on Windows (`None` on non-Windows or UNC shares).
#[must_use]
pub fn volume_serial(root: &Path) -> Option<u32> {
    #[cfg(windows)]
    {
        crate::windows::fs_meta::volume_serial(root)
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        None
    }
}

/// Physical file identity `(device_or_volume, inode_or_file_index)` so callers can detect
/// hardlinks pointing to the same underlying file data.
#[must_use]
pub fn file_identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        crate::windows::fs_meta::file_identity(path)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::symlink_metadata(path)
            .ok()
            .map(|m| (m.dev(), m.ino()))
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = path;
        None
    }
}
