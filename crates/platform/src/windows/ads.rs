// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Windows NTFS Alternate Data Streams (`:arke.tags`, `:arke.note`) with timestamp preservation.
//!
//! Safety invariants:
//! - Only targets local drive-letter volumes where `GetVolumeInformationW` reports
//!   `FILE_NAMED_STREAMS` (cached per volume root). Never touches UNC shares or non-NTFS volumes.
//! - Rejects any base path containing `:` after the drive prefix to prevent stream-name injection.
//! - Never opens cloud online-only placeholders (`OFFLINE` / `RECALL_ON_OPEN` /
//!   `RECALL_ON_DATA_ACCESS`) so OneDrive/Google Drive files are never hydrated unexpectedly.
//! - Saves and restores exact `CreationTime`, `LastAccessTime`, and `LastWriteTime` via
//!   `GetFileTime` / `SetFileTime` around every write or delete.

use std::collections::HashMap;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;

use arke_core::wide;
use parking_lot::Mutex;
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, FILETIME, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    CREATE_ALWAYS, CreateFileW, DeleteFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
    FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES,
    GetFileAttributesW, GetFileTime, GetVolumeInformationW, INVALID_FILE_ATTRIBUTES, OPEN_EXISTING,
    ReadFile, SetFileTime, WriteFile,
};
use windows::core::{Owned, PCWSTR};

use crate::ads::{
    CatalogStreams, MAX_NOTE_BYTES, MAX_TAGS_BYTES, decode_note, decode_tags, encode_note,
    encode_tags,
};

/// `FILE_NAMED_STREAMS` volume capability flag (`GetVolumeInformationW`).
const FILE_NAMED_STREAMS: u32 = 0x0004_0000;

/// Stream suffixes written alongside local NTFS items.
const TAGS_STREAM: &str = ":arke.tags";
const NOTE_STREAM: &str = ":arke.note";

/// Attributes indicating a file whose contents live in the cloud (never open or write streams).
const CLOUD_PLACEHOLDER_MASK: u32 = FILE_ATTRIBUTE_OFFLINE.0
    | FILE_ATTRIBUTE_RECALL_ON_OPEN.0
    | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0;

static VOLUME_CAPS: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();

/// Extracts `X:\` volume root from a local drive-letter path, rejecting UNC paths and any path
/// containing an unexpected `:` (which would inject an alternate stream name).
fn local_drive_root(path: &Path) -> Option<String> {
    let raw = path.to_str()?;
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    let bytes = stripped.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return None;
    }
    if bytes[2] != b'\\' && bytes[2] != b'/' {
        return None;
    }
    // Reject any colon beyond the drive prefix (`C:`) to block ADS path injection.
    if stripped[2..].contains(':') {
        return None;
    }
    let drive = char::from(bytes[0].to_ascii_uppercase());
    Some(format!("{drive}:\\"))
}

/// Whether `path`'s local drive supports NTFS Alternate Data Streams (`FILE_NAMED_STREAMS`).
fn supports_named_streams(path: &Path) -> bool {
    let Some(root) = local_drive_root(path) else {
        return false;
    };
    let cache = VOLUME_CAPS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&supported) = cache.lock().get(&root) {
        return supported;
    }
    let wide_root = wide(std::ffi::OsStr::new(&root));
    let mut flags = 0u32;
    // SAFETY: `wide_root` is NUL-terminated UTF-16; `flags` is a valid out pointer and all other
    // optional buffers are `None`.
    let ok = unsafe {
        GetVolumeInformationW(
            PCWSTR(wide_root.as_ptr()),
            None,
            None,
            None,
            Some(&raw mut flags),
            None,
        )
    }
    .is_ok();
    let supported = ok && (flags & FILE_NAMED_STREAMS != 0);
    cache.lock().insert(root, supported);
    supported
}

/// Builds a NUL-terminated UTF-16 verbatim path for `path` plus an optional stream suffix.
fn extended_wide_with_suffix(path: &Path, suffix: &str) -> Vec<u16> {
    let verbatim = arke_core::path::verbatim(path);
    let mut wide: Vec<u16> = verbatim.as_os_str().encode_wide().collect();
    if !suffix.is_empty() {
        wide.extend(suffix.encode_utf16());
    }
    wide.push(0);
    wide
}

fn file_attributes(path: &Path) -> Option<u32> {
    let wide = extended_wide_with_suffix(path, "");
    // SAFETY: `wide` is NUL-terminated UTF-16.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    (attrs != INVALID_FILE_ATTRIBUTES).then_some(attrs)
}

fn open_attr_handle(path: &Path, is_dir: bool) -> io::Result<Owned<HANDLE>> {
    let wide = extended_wide_with_suffix(path, "");
    let flags = if is_dir {
        FILE_FLAG_BACKUP_SEMANTICS
    } else {
        FILE_ATTRIBUTE_NORMAL
    };
    // SAFETY: `wide` is NUL-terminated UTF-16; all arguments are valid Win32 constants.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            (FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )
    }?;
    if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `CreateFileW` succeeded and returned an owned valid handle.
    Ok(unsafe { Owned::new(handle) })
}

fn write_or_delete_stream(path: &Path, suffix: &str, data: Option<&[u8]>) -> io::Result<()> {
    let wide = extended_wide_with_suffix(path, suffix);
    let Some(bytes) = data else {
        // SAFETY: `wide` is NUL-terminated UTF-16.
        let res = unsafe { DeleteFileW(PCWSTR(wide.as_ptr())) };
        if let Err(err) = res {
            let code = err.code().0 as u32 & 0xFFFF;
            if code != ERROR_FILE_NOT_FOUND.0 && code != ERROR_PATH_NOT_FOUND.0 {
                return Err(io::Error::from(err));
            }
        }
        return Ok(());
    };
    // SAFETY: `wide` is NUL-terminated UTF-16; standard Win32 flags.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }?;
    if raw.is_invalid() || raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `CreateFileW` succeeded and returned a valid handle.
    let handle = unsafe { Owned::new(raw) };
    let mut offset = 0usize;
    while offset < bytes.len() {
        let mut written = 0u32;
        // SAFETY: `*handle` is a valid writable file handle; `&bytes[offset..]` is a valid slice.
        unsafe {
            WriteFile(
                *handle,
                Some(&bytes[offset..]),
                Some(&raw mut written),
                None,
            )
        }?;
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "NTFS ADS WriteFile wrote 0 bytes",
            ));
        }
        offset += written as usize;
    }
    Ok(())
}

fn read_stream_bounded(path: &Path, suffix: &str, cap: usize) -> io::Result<Option<Vec<u8>>> {
    let wide = extended_wide_with_suffix(path, suffix);
    // SAFETY: `wide` is NUL-terminated UTF-16; standard Win32 flags.
    let raw = match unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    } {
        Ok(h) => h,
        Err(err) => {
            let code = err.code().0 as u32 & 0xFFFF;
            if code == ERROR_FILE_NOT_FOUND.0 || code == ERROR_PATH_NOT_FOUND.0 {
                return Ok(None);
            }
            return Err(io::Error::from(err));
        }
    };
    if raw.is_invalid() || raw == INVALID_HANDLE_VALUE {
        return Ok(None);
    }
    // SAFETY: `CreateFileW` succeeded and returned a valid handle.
    let handle = unsafe { Owned::new(raw) };
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    while out.len() < cap {
        let want = (cap - out.len()).min(buf.len());
        let mut read = 0u32;
        // SAFETY: `*handle` is a valid readable handle; `&mut buf[..want]` is valid writable memory.
        unsafe { ReadFile(*handle, Some(&mut buf[..want]), Some(&raw mut read), None) }?;
        if read == 0 {
            break;
        }
        out.extend_from_slice(&buf[..read as usize]);
    }
    Ok((!out.is_empty()).then_some(out))
}

/// Writes or clears `:arke.tags` and `:arke.note` on `path` while preserving exact timestamps.
pub(crate) fn write_catalog_streams(
    path: &Path,
    tags: &[String],
    note: Option<&str>,
) -> io::Result<bool> {
    if !supports_named_streams(path) {
        return Ok(false);
    }
    let Some(attrs) = file_attributes(path) else {
        return Ok(false);
    };
    if attrs & CLOUD_PLACEHOLDER_MASK != 0 || attrs & FILE_ATTRIBUTE_READONLY.0 != 0 {
        return Ok(false);
    }
    let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
    let attr_handle = open_attr_handle(path, is_dir)?;
    let mut created = FILETIME::default();
    let mut accessed = FILETIME::default();
    let mut written = FILETIME::default();
    // SAFETY: `*attr_handle` is a valid handle with `FILE_READ_ATTRIBUTES`; all out pointers are valid.
    unsafe {
        GetFileTime(
            *attr_handle,
            Some(&raw mut created),
            Some(&raw mut accessed),
            Some(&raw mut written),
        )
    }?;

    let tags_bytes = encode_tags(tags);
    let note_bytes = encode_note(note);
    let r1 = write_or_delete_stream(path, TAGS_STREAM, tags_bytes.as_deref());
    let r2 = write_or_delete_stream(path, NOTE_STREAM, note_bytes.as_deref());

    // Always restore original timestamps even if one stream write failed.
    // SAFETY: `*attr_handle` is a valid handle with `FILE_WRITE_ATTRIBUTES`; timestamps are valid.
    let _ = unsafe {
        SetFileTime(
            *attr_handle,
            Some(&raw const created),
            Some(&raw const accessed),
            Some(&raw const written),
        )
    };
    r1?;
    r2?;
    Ok(true)
}

/// Reads `:arke.tags` and `:arke.note` from `path` without touching cloud placeholders.
pub(crate) fn read_catalog_streams(path: &Path) -> io::Result<Option<CatalogStreams>> {
    if !supports_named_streams(path) {
        return Ok(None);
    }
    let Some(attrs) = file_attributes(path) else {
        return Ok(None);
    };
    if attrs & CLOUD_PLACEHOLDER_MASK != 0 {
        return Ok(None);
    }
    let tags =
        read_stream_bounded(path, TAGS_STREAM, MAX_TAGS_BYTES)?.map_or_default(|b| decode_tags(&b));
    let note =
        read_stream_bounded(path, NOTE_STREAM, MAX_NOTE_BYTES)?.and_then(|b| decode_note(&b));
    let streams = CatalogStreams { tags, note };
    Ok((!streams.is_empty()).then_some(streams))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unc_and_colon_injected_paths() {
        assert!(local_drive_root(Path::new(r"\\server\share\a.txt")).is_none());
        assert!(local_drive_root(Path::new(r"C:\tmp\evil.txt:other")).is_none());
        assert_eq!(
            local_drive_root(Path::new(r"c:\tmp\good.txt")).as_deref(),
            Some(r"C:\")
        );
    }

    #[test]
    fn write_read_delete_preserves_timestamps_and_survives_rename() {
        let dir = crate::windows::long_tempdir("arke-ads-");
        let file = dir.path().join("poster.psd");
        std::fs::write(&file, b"8BPS-sample").unwrap();
        if !supports_named_streams(&file) {
            return;
        }
        // Set an older fixed timestamp so any unintentional mtime bump is caught immediately.
        let fixed = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        crate::windows::set_file_times(&file, fixed).unwrap();
        let before_mtime = std::fs::metadata(&file).unwrap().modified().unwrap();

        let wrote = write_catalog_streams(
            &file,
            &["Print".to_owned(), "VIP".to_owned()],
            Some("Approved for CMYK offset"),
        )
        .unwrap();
        assert!(wrote);

        let after_write_mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
        assert_eq!(
            before_mtime, after_write_mtime,
            "writing NTFS ADS must preserve LastWriteTime"
        );

        let read_back = read_catalog_streams(&file)
            .unwrap()
            .expect("streams should exist");
        assert_eq!(read_back.tags, vec!["Print".to_owned(), "VIP".to_owned()]);
        assert_eq!(read_back.note.as_deref(), Some("Approved for CMYK offset"));

        // External rename outside CatalogStore: ADS must travel with the file!
        let moved = dir.path().join("poster_final_v2.psd");
        std::fs::rename(&file, &moved).unwrap();
        let after_move = read_catalog_streams(&moved)
            .unwrap()
            .expect("streams must survive external rename");
        assert_eq!(after_move, read_back);

        // Clearing tags and note removes both streams and still preserves mtime.
        let cleared = write_catalog_streams(&moved, &[], None).unwrap();
        assert!(cleared);
        assert!(read_catalog_streams(&moved).unwrap().is_none());
        let after_clear_mtime = std::fs::metadata(&moved).unwrap().modified().unwrap();
        assert_eq!(
            before_mtime, after_clear_mtime,
            "clearing NTFS ADS must preserve LastWriteTime"
        );
    }
}
