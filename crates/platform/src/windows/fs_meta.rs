// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Windows filesystem metadata queries: cloud placeholder flags, volume serial numbers, and
//! physical file identity `(volume_serial, file_index)` for NTFS hardlink deduplication.

use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::fs::MetadataExt as _;
use std::path::Path;

use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_OFFLINE,
    FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
    GetVolumeInformationW, OPEN_EXISTING,
};
use windows::core::{Owned, PCWSTR};

/// Attribute mask indicating an online-only cloud placeholder (OneDrive Files On-Demand, etc.).
const CLOUD_PLACEHOLDER_MASK: u32 = FILE_ATTRIBUTE_OFFLINE.0
    | FILE_ATTRIBUTE_RECALL_ON_OPEN.0
    | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0;

/// Whether Windows file attribute bits (`MetadataExt::file_attributes()`) mark an online-only
/// cloud placeholder whose content must not be read automatically by background scanners.
#[must_use]
pub const fn is_cloud_placeholder_attrs(attrs: u32) -> bool {
    (attrs & CLOUD_PLACEHOLDER_MASK) != 0
}

/// Whether `path` is an online-only cloud placeholder without hydrating it.
#[must_use]
pub fn is_cloud_placeholder(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| is_cloud_placeholder_attrs(m.file_attributes()))
}

/// Volume serial number for `root` (`None` on UNC shares or inaccessible roots).
#[must_use]
pub fn volume_serial(root: &Path) -> Option<u32> {
    let mut wide: Vec<u16> = root.as_os_str().encode_wide().collect();
    if !wide.ends_with(&[u16::from(b'\\')]) {
        wide.push(u16::from(b'\\'));
    }
    wide.push(0);
    let mut serial = 0u32;
    // SAFETY: `wide` is NUL-terminated UTF-16 and `serial` is a valid out pointer.
    let ok = unsafe {
        GetVolumeInformationW(
            PCWSTR(wide.as_ptr()),
            None,
            Some(&raw mut serial),
            None,
            None,
            None,
        )
    }
    .is_ok();
    (ok && serial != 0).then_some(serial)
}

/// Physical file identity `(volume_serial, file_index)` for `path` without hydrating cloud files
/// or following symlinks. Two NTFS hardlinks to the same data return the exact same identity.
#[must_use]
pub fn file_identity(path: &Path) -> Option<(u64, u64)> {
    let verbatim = arke_core::path::verbatim(path);
    let mut wide: Vec<u16> = verbatim.as_os_str().encode_wide().collect();
    wide.push(0);
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 path; opening with `FILE_READ_ATTRIBUTES`
    // and `FILE_FLAG_OPEN_REPARSE_POINT` reads metadata only without hydrating placeholders.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .ok()?;
    // SAFETY: `handle` is a fresh OS handle owned exclusively by this scope.
    let handle = unsafe { Owned::new(handle) };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is valid and `info` is a valid out struct.
    unsafe { GetFileInformationByHandle(*handle, &raw mut info) }.ok()?;
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if info.dwVolumeSerialNumber == 0 && index == 0 {
        return None;
    }
    Some((u64::from(info.dwVolumeSerialNumber), index))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardlinks_share_file_identity_while_distinct_files_differ() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.bin");
        let b = dir.path().join("b.bin");
        let c = dir.path().join("c.bin");
        std::fs::write(&a, b"identical payload").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        std::fs::write(&c, b"identical payload").unwrap();

        let id_a = file_identity(&a).expect("identity for a");
        let id_b = file_identity(&b).expect("identity for hardlink b");
        let id_c = file_identity(&c).expect("identity for distinct copy c");
        assert_eq!(id_a, id_b, "NTFS hardlinks must share file_identity");
        assert_ne!(
            id_a, id_c,
            "independent files must have distinct file_identity"
        );
    }
}
