// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Cross-platform facade for mounting virtual disk images (`.iso`, `.vhd`, `.vhdx`).

use std::io;
use std::path::{Path, PathBuf};

/// Returns `true` when `path` is a mountable virtual disk image (`.iso`, `.vhd`, `.vhdx`).
#[must_use]
pub fn is_mountable_image(path: &Path) -> bool {
    #[cfg(windows)]
    {
        crate::windows::vdisk::is_mountable_image(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Mounts a virtual disk image and returns the mounted volume root when immediately available.
pub fn mount_virtual_disk(path: &Path) -> io::Result<Option<PathBuf>> {
    #[cfg(windows)]
    {
        crate::windows::vdisk::mount_virtual_disk(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "virtual disk mounting is only supported on Windows",
        ))
    }
}
