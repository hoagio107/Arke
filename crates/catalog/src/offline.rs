// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Offline drive & removable media snapshots (`%LOCALAPPDATA%\Arke\offline\`).
//!
//! Captures a compressed directory listing of a USB drive, external disk, or network share so users
//! can browse and search its files even after the drive is unplugged.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use serde::{Deserialize, Serialize};

use crate::store::{modified_unix, now_unix, write_atomic};

/// Current manifest schema version.
pub const OFFLINE_VERSION: u32 = 1;

/// Unique identifier for a snapshotted volume (derived from serial number or normalized root).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VolumeId(pub String);

/// Metadata describing one snapshotted drive or share.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflineVolume {
    /// Stable filesystem-safe id (used as `<id>.snap.z`).
    pub id: VolumeId,
    /// Human-readable label (e.g. `"DONGTEXT"`, `"USB Drive"`).
    pub label: String,
    /// Last known mount root (e.g. `F:\` or `\\nas\backup`).
    pub root_hint: PathBuf,
    /// Volume serial number if reported by the OS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<u32>,
    /// Total capacity in bytes at capture time (0 if unknown).
    #[serde(default)]
    pub total_bytes: u64,
    /// Free bytes at capture time (0 if unknown).
    #[serde(default)]
    pub free_bytes: u64,
    /// Number of files in the snapshot.
    #[serde(default)]
    pub file_count: u64,
    /// Number of folders in the snapshot.
    #[serde(default)]
    pub folder_count: u64,
    /// Unix timestamp (seconds) when captured.
    #[serde(default)]
    pub captured_at: i64,
    /// Whether to refresh automatically when this drive is plugged back in.
    #[serde(default)]
    pub auto_refresh: bool,
}

impl OfflineVolume {
    /// Friendly display name combining label and mount root hint (e.g. `DONGTEXT (F:)`).
    #[must_use]
    pub fn display_name(&self) -> String {
        let hint = self
            .root_hint
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_owned();
        if self.label.trim().is_empty() {
            hint
        } else if hint.is_empty() || self.label.eq_ignore_ascii_case(&hint) {
            self.label.clone()
        } else {
            format!("{} ({hint})", self.label)
        }
    }
}

/// Top-level index stored in `%LOCALAPPDATA%\Arke\offline\manifest.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflineManifest {
    /// Schema version.
    #[serde(default = "default_version")]
    pub version: u32,
    /// All saved offline volumes.
    #[serde(default)]
    pub volumes: Vec<OfflineVolume>,
}

const fn default_version() -> u32 {
    OFFLINE_VERSION
}

impl Default for OfflineManifest {
    fn default() -> Self {
        Self {
            version: OFFLINE_VERSION,
            volumes: Vec::new(),
        }
    }
}

/// One file or folder captured inside an offline drive snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflineEntry {
    /// Forward-slash-normalized path relative to volume root (e.g. `Orders/2026/Banner.psd`).
    pub rel_path: String,
    /// Size in bytes (0 for folders).
    pub size: u64,
    /// Modified Unix timestamp in seconds (0 if unknown).
    pub modified: i64,
    /// Whether this entry is a folder.
    pub is_dir: bool,
}

impl OfflineEntry {
    /// Entry's base file/folder name.
    #[must_use]
    pub fn name(&self) -> &str {
        self.rel_path
            .rsplit_once('/')
            .map_or(self.rel_path.as_str(), |(_, name)| name)
    }

    /// Parent relative directory (`""` for root-level entries).
    #[must_use]
    pub fn parent_rel(&self) -> &str {
        self.rel_path
            .rsplit_once('/')
            .map_or("", |(parent, _)| parent)
    }
}

/// Full loaded snapshot for one offline volume.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflineSnapshot {
    /// Volume summary metadata.
    pub volume: OfflineVolume,
    /// All captured entries.
    pub entries: Vec<OfflineEntry>,
}

/// Live progress while capturing an offline drive snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SnapshotProgress {
    /// Files captured so far.
    pub files: u64,
    /// Folders captured so far.
    pub folders: u64,
}

/// Errors returned while capturing, saving, or loading offline snapshots.
#[derive(Debug, thiserror::Error)]
pub enum OfflineError {
    /// Filesystem I/O error.
    #[error("offline snapshot I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Serialization error.
    #[error("offline snapshot format error: {0}")]
    Json(#[from] serde_json::Error),
    /// Snapshot capture was cancelled.
    #[error("offline snapshot cancelled")]
    Cancelled,
}

/// Builds a filesystem-safe volume id from an optional OS serial number and root path.
#[must_use]
pub fn make_volume_id(serial: Option<u32>, root: &Path) -> VolumeId {
    if let Some(s) = serial
        && s != 0
    {
        return VolumeId(format!("vol-{s:08x}"));
    }
    let hash = blake3::hash(root.to_string_lossy().to_lowercase().as_bytes());
    let hex = hash.to_hex();
    VolumeId(format!("root-{}", &hex[..16]))
}

/// Maximum compressed snapshot file size read from disk (64 MiB).
const MAX_COMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum decompressed snapshot JSON payload (256 MiB, prevents zlib decompression bombs).
const MAX_DECOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;

fn manifest_path(base_dir: &Path) -> PathBuf {
    base_dir.join("manifest.json")
}

/// Validates that `id` is a safe single-component ASCII filename stem (`[A-Za-z0-9_-]{1,64}`)
/// before joining it with `base_dir`, blocking `..`, `/`, `\`, and NUL path traversal.
fn validate_volume_id(id: &VolumeId) -> Result<&str, OfflineError> {
    let raw = id.0.as_str();
    let valid = !raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid {
        return Err(OfflineError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid offline volume id: {raw:?}"),
        )));
    }
    Ok(raw)
}

fn snapshot_path(base_dir: &Path, id: &VolumeId) -> Result<PathBuf, OfflineError> {
    let safe = validate_volume_id(id)?;
    Ok(base_dir.join(format!("{safe}.snap.z")))
}

pub(crate) fn is_symlink_or_junction(ft: &std::fs::FileType) -> bool {
    if ft.is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt as _;
        ft.is_symlink_dir() || ft.is_symlink_file()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Loads `manifest.json` from `base_dir` (returns empty manifest when missing).
pub fn load_manifest(base_dir: &Path) -> Result<OfflineManifest, OfflineError> {
    let path = manifest_path(base_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(OfflineManifest::default());
        }
        Err(err) => return Err(OfflineError::Io(err)),
    };
    Ok(serde_json::from_str(&text)?)
}

/// Saves `manifest.json` atomically into `base_dir`.
pub fn save_manifest(base_dir: &Path, manifest: &OfflineManifest) -> Result<(), OfflineError> {
    let json = serde_json::to_vec_pretty(manifest)?;
    write_atomic(&manifest_path(base_dir), &json)?;
    Ok(())
}

/// Walks `root` on a background thread and returns a full [`OfflineSnapshot`].
pub fn capture_snapshot(
    root: &Path,
    mut volume: OfflineVolume,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(SnapshotProgress),
) -> Result<OfflineSnapshot, OfflineError> {
    let mut entries: Vec<OfflineEntry> = Vec::new();
    let mut progress = SnapshotProgress::default();
    let mut stack: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];

    while let Some((dir, rel_dir)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(OfflineError::Cancelled);
        }
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for item in read.flatten() {
            if cancel.load(Ordering::Relaxed) {
                return Err(OfflineError::Cancelled);
            }
            let Ok(ft) = item.file_type() else {
                continue;
            };
            if is_symlink_or_junction(&ft) {
                continue;
            }
            let name = item.file_name();
            let name_str = name.to_string_lossy();
            let is_dir = ft.is_dir();
            if is_dir && arke_core::index::is_skipped_dir(&name_str) {
                continue;
            }
            let rel_path = if rel_dir.is_empty() {
                name_str.into_owned()
            } else {
                format!("{rel_dir}/{name_str}")
            };
            let (size, modified) = item.metadata().map_or((0, 0), |m| {
                (if is_dir { 0 } else { m.len() }, modified_unix(&m))
            });
            entries.push(OfflineEntry {
                rel_path: rel_path.clone(),
                size,
                modified,
                is_dir,
            });
            if is_dir {
                progress.folders += 1;
                stack.push((item.path(), rel_path));
            } else {
                progress.files += 1;
            }
            if (progress.files + progress.folders).is_multiple_of(512) {
                on_progress(progress);
            }
        }
    }
    on_progress(progress);

    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    volume.file_count = progress.files;
    volume.folder_count = progress.folders;
    volume.captured_at = now_unix();
    Ok(OfflineSnapshot { volume, entries })
}

/// Writes `snapshot` compressed into `base_dir/<id>.snap.z` and updates `manifest.json`.
pub fn save_snapshot(base_dir: &Path, snapshot: &OfflineSnapshot) -> Result<(), OfflineError> {
    std::fs::create_dir_all(base_dir)?;
    let raw = serde_json::to_vec(snapshot)?;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&raw)?;
    let compressed = encoder.finish()?;
    let snap_path = snapshot_path(base_dir, &snapshot.volume.id)?;
    write_atomic(&snap_path, &compressed)?;

    let mut manifest = load_manifest(base_dir)?;
    if let Some(existing) = manifest
        .volumes
        .iter_mut()
        .find(|v| v.id == snapshot.volume.id)
    {
        *existing = snapshot.volume.clone();
    } else {
        manifest.volumes.push(snapshot.volume.clone());
    }
    manifest.volumes.sort_by(|a, b| a.label.cmp(&b.label));
    save_manifest(base_dir, &manifest)?;
    Ok(())
}

/// Loads one compressed snapshot from `base_dir/<id>.snap.z` with strict read and decompression
/// size caps.
pub fn load_snapshot(base_dir: &Path, id: &VolumeId) -> Result<OfflineSnapshot, OfflineError> {
    let path = snapshot_path(base_dir, id)?;
    let file = std::fs::File::open(&path)?;
    let mut compressed = Vec::new();
    let n_comp = file
        .take(MAX_COMPRESSED_BYTES + 1)
        .read_to_end(&mut compressed)?;
    if (n_comp as u64) > MAX_COMPRESSED_BYTES {
        return Err(OfflineError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "offline snapshot exceeds compressed size limit",
        )));
    }
    let mut raw = Vec::new();
    let n_raw = ZlibDecoder::new(&compressed[..])
        .take(MAX_DECOMPRESSED_BYTES + 1)
        .read_to_end(&mut raw)?;
    if (n_raw as u64) > MAX_DECOMPRESSED_BYTES {
        return Err(OfflineError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "offline snapshot exceeds decompressed size limit",
        )));
    }
    Ok(serde_json::from_slice(&raw)?)
}

/// Removes an offline snapshot file and its manifest entry.
pub fn delete_snapshot(base_dir: &Path, id: &VolumeId) -> Result<(), OfflineError> {
    let path = snapshot_path(base_dir, id)?;
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    let mut manifest = load_manifest(base_dir)?;
    manifest.volumes.retain(|v| v.id != *id);
    save_manifest(base_dir, &manifest)?;
    Ok(())
}

fn cmp_name_ignore_case(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.chars().flat_map(char::to_lowercase);
    let mut bi = b.chars().flat_map(char::to_lowercase);
    loop {
        match (ai.next(), bi.next()) {
            (Some(ca), Some(cb)) => {
                let ord = ca.cmp(&cb);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
        }
    }
}

/// Lists direct children of `rel_dir` (`""` for the root of the snapshotted volume), folders first.
///
/// Uses binary search over `snapshot.entries` (sorted by `rel_path`) for non-root folders so even
/// 100k-entry snapshots open subfolders in microseconds.
#[must_use]
pub fn list_dir<'a>(snapshot: &'a OfflineSnapshot, rel_dir: &str) -> Vec<&'a OfflineEntry> {
    let target = rel_dir.trim_matches('/');
    let mut out: Vec<&'a OfflineEntry> = if target.is_empty() {
        snapshot
            .entries
            .iter()
            .filter(|e| !e.rel_path.contains('/'))
            .collect()
    } else {
        let prefix = format!("{target}/");
        let start = snapshot
            .entries
            .partition_point(|e| e.rel_path.as_str() < prefix.as_str());
        snapshot.entries[start..]
            .iter()
            .take_while(|e| e.rel_path.starts_with(prefix.as_str()))
            .filter(|e| !e.rel_path[prefix.len()..].contains('/'))
            .collect()
    };
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| cmp_name_ignore_case(a.name(), b.name()))
    });
    out
}

/// Searches `snapshot` using Arke's [`arke_core::index_query::Query`] and full
/// [`arke_core::filter::QueryMatcher`] syntax (`^prefix`, `.ext$`, `!exclude`, `dir\name`, pinyin),
/// returning up to `limit` matching entries.
#[must_use]
pub fn search_snapshot<'a>(
    snapshot: &'a OfflineSnapshot,
    query: &arke_core::index_query::Query,
    limit: usize,
) -> Vec<&'a OfflineEntry> {
    if query.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut matcher = arke_core::filter::QueryMatcher::from_query(query);
    let mut out = Vec::new();
    for entry in &snapshot.entries {
        let name = entry.name();
        if !query.accepts(name, entry.is_dir, entry.size, entry.modified) {
            continue;
        }
        if !matcher.is_empty() && !matcher.matches(name, &entry.rel_path) {
            continue;
        }
        out.push(entry);
        if out.len() >= limit {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_save_load_browse_and_search_offline_snapshot() {
        let drive = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();

        let sub = drive.path().join("Clients").join("KNC");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("Logo.psd"), vec![1u8; 4096]).unwrap();
        std::fs::write(drive.path().join("Notes.txt"), b"hello").unwrap();

        let vol = OfflineVolume {
            id: make_volume_id(Some(0x1234_ABCD), drive.path()),
            label: "BackupHDD".into(),
            root_hint: drive.path().to_path_buf(),
            serial: Some(0x1234_ABCD),
            total_bytes: 1_000_000,
            free_bytes: 500_000,
            file_count: 0,
            folder_count: 0,
            captured_at: 0,
            auto_refresh: true,
        };
        let cancel = AtomicBool::new(false);
        let snap = capture_snapshot(drive.path(), vol, &cancel, &mut |_| {}).unwrap();
        assert_eq!(snap.volume.file_count, 2);
        assert_eq!(snap.volume.folder_count, 2);

        save_snapshot(store.path(), &snap).unwrap();
        let manifest = load_manifest(store.path()).unwrap();
        assert_eq!(manifest.volumes.len(), 1);

        let loaded = load_snapshot(store.path(), &snap.volume.id).unwrap();
        assert_eq!(loaded.entries.len(), 4);

        let root_items = list_dir(&loaded, "");
        assert_eq!(root_items.len(), 2);
        assert!(root_items[0].is_dir);
        assert_eq!(root_items[0].name(), "Clients");
        assert_eq!(root_items[1].name(), "Notes.txt");

        let knc_items = list_dir(&loaded, "Clients/KNC");
        assert_eq!(knc_items.len(), 1);
        assert_eq!(knc_items[0].name(), "Logo.psd");

        let q = arke_core::index_query::Query::parse(
            "ext:psd logo",
            arke_core::index_query::Clock::default(),
        );
        let hits = search_snapshot(&loaded, &q, 50);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].rel_path, "Clients/KNC/Logo.psd");

        delete_snapshot(store.path(), &snap.volume.id).unwrap();
        assert!(load_manifest(store.path()).unwrap().volumes.is_empty());
    }
}
