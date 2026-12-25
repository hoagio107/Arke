// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Cross-platform facade for NTFS Alternate Data Streams (`:arke.tags` and `:arke.note`).
//!
//! Mirroring Arke catalog tags and notes into NTFS streams lets metadata travel with local NTFS
//! files even when they are moved or renamed outside Arke (e.g. in CorelDRAW, Photoshop, or File
//! Explorer), while preserving the primary file's `CreationTime`, `LastAccessTime`, and
//! `LastWriteTime` untouched. On non-Windows targets (and non-NTFS volumes on Windows), all calls
//! degrade cleanly to no-ops.

use std::io;
use std::path::Path;

/// Maximum serialized UTF-8 byte size for `:arke.tags` (4 KiB).
pub const MAX_TAGS_BYTES: usize = 4 * 1024;

/// Maximum number of tag names persisted in `:arke.tags`.
pub const MAX_TAG_COUNT: usize = 64;

/// Maximum serialized UTF-8 byte size for `:arke.note` (64 KiB).
pub const MAX_NOTE_BYTES: usize = 64 * 1024;

/// Catalog tags and note read from a file's NTFS Alternate Data Streams.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogStreams {
    /// Sanitized tag names stored in `:arke.tags`.
    pub tags: Vec<String>,
    /// User note stored in `:arke.note`, if present and non-empty.
    pub note: Option<String>,
}

impl CatalogStreams {
    /// Whether both tags and note are absent.
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty() && self.note.is_none()
    }
}

/// Encodes `tags` as bounded newline-separated UTF-8 bytes for `:arke.tags`. Returns `None` when
/// no valid tag names remain (which signals deleting the stream).
pub fn encode_tags(tags: &[String]) -> Option<Vec<u8>> {
    let mut out = String::new();
    let mut seen: Vec<String> = Vec::new();
    for raw in tags {
        let cleaned = sanitize_tag(raw);
        if cleaned.is_empty() {
            continue;
        }
        let lower = cleaned.to_lowercase();
        if seen.contains(&lower) {
            continue;
        }
        let extra = cleaned.len() + usize::from(!out.is_empty());
        if seen.len() >= MAX_TAG_COUNT || out.len().saturating_add(extra) > MAX_TAGS_BYTES {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&cleaned);
        seen.push(lower);
    }
    (!out.is_empty()).then(|| out.into_bytes())
}

/// Decodes `:arke.tags` bytes with strict size and count caps.
pub fn decode_tags(bytes: &[u8]) -> Vec<String> {
    let slice = &bytes[..bytes.len().min(MAX_TAGS_BYTES)];
    let text = String::from_utf8_lossy(slice);
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for line in text.lines() {
        let cleaned = sanitize_tag(line);
        if cleaned.is_empty() {
            continue;
        }
        let lower = cleaned.to_lowercase();
        if seen.contains(&lower) {
            continue;
        }
        seen.push(lower);
        out.push(cleaned);
        if out.len() >= MAX_TAG_COUNT {
            break;
        }
    }
    out
}

/// Encodes an optional user note as bounded UTF-8 bytes for `:arke.note`, truncating cleanly on a
/// UTF-8 character boundary if needed. Returns `None` when empty (which signals deleting the
/// stream).
pub fn encode_note(note: Option<&str>) -> Option<Vec<u8>> {
    let raw = note?;
    let stripped: String = raw.chars().filter(|&c| c != '\0').collect();
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return None;
    }
    let end = floor_char_boundary(trimmed, MAX_NOTE_BYTES);
    let bounded = trimmed[..end].trim_end();
    (!bounded.is_empty()).then(|| bounded.as_bytes().to_vec())
}

/// Decodes `:arke.note` bytes with strict UTF-8 and size bounds.
pub fn decode_note(bytes: &[u8]) -> Option<String> {
    let slice = &bytes[..bytes.len().min(MAX_NOTE_BYTES)];
    let text = String::from_utf8_lossy(slice);
    let stripped: String = text.chars().filter(|&c| c != '\0').collect();
    let trimmed = stripped.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn sanitize_tag(raw: &str) -> String {
    raw.chars()
        .filter(|&c| !c.is_control() && c != '\0')
        .collect::<String>()
        .trim()
        .to_owned()
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut i = max_bytes;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Writes or clears `:arke.tags` and `:arke.note` on `path` while preserving all file timestamps.
/// Returns `Ok(true)` if streams were updated on an NTFS volume, `Ok(false)` if skipped cleanly
/// (non-Windows, non-NTFS volume, cloud placeholder, read-only, or missing file).
pub fn write_catalog_streams(path: &Path, tags: &[String], note: Option<&str>) -> io::Result<bool> {
    #[cfg(windows)]
    {
        crate::windows::ads::write_catalog_streams(path, tags, note)
    }
    #[cfg(not(windows))]
    {
        let _ = (path, tags, note);
        Ok(false)
    }
}

/// Reads `:arke.tags` and `:arke.note` from `path` without modifying the file or hydrating cloud
/// placeholders. Returns `Ok(None)` if neither stream is present or the volume does not support
/// named streams.
pub fn read_catalog_streams(path: &Path) -> io::Result<Option<CatalogStreams>> {
    #[cfg(windows)]
    {
        crate::windows::ads::read_catalog_streams(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_round_trip_dedups_and_sanitizes_control_chars() {
        let encoded = encode_tags(&[
            "  Print Ready \r\n".to_owned(),
            "print ready".to_owned(),
            "Client\0VIP".to_owned(),
            "   ".to_owned(),
        ])
        .expect("non-empty tags should encode");
        assert_eq!(
            decode_tags(&encoded),
            vec!["Print Ready".to_owned(), "ClientVIP".to_owned()]
        );
        assert!(encode_tags(&["  ".to_owned()]).is_none());
    }

    #[test]
    fn note_encoding_respects_utf8_char_boundaries_at_cap() {
        // Multi-byte Vietnamese text exceeding 64 KiB must truncate on a valid UTF-8 boundary.
        let chunk = "Thiết kế in ấn — ";
        let huge = chunk.repeat((MAX_NOTE_BYTES / chunk.len()) + 5);
        let encoded = encode_note(Some(&huge)).expect("note should encode");
        assert!(encoded.len() <= MAX_NOTE_BYTES);
        assert!(std::str::from_utf8(&encoded).is_ok());
        assert!(encode_note(Some("   \0  ")).is_none());
    }
}
