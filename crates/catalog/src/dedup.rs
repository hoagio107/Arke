// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Three-stage content-identity duplicate file finder powered by BLAKE3:
//!
//! 1. **Size grouping:** walks roots (skipping symlinks, 0-byte files, and online-only cloud
//!    placeholders) and eliminates unique sizes with zero file reads.
//! 2. **Sampled BLAKE3 (`3 × 16 KiB`):** hashes head, middle, and tail of size-colliding files.
//! 3. **Full-byte BLAKE3 verification:** streams entire files that share both size and sample
//!    hash so only mathematically identical files are grouped.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::offline::is_symlink_or_junction;
use crate::store::{modified_unix, normalize_path};

/// Sample window size (16 KiB) read at head, middle, and tail during Stage 2.
const SAMPLE_WINDOW: u64 = 16 * 1024;
/// Streaming buffer size (64 KiB) used during full BLAKE3 hashing.
const FULL_BUF_SIZE: usize = 64 * 1024;

/// File category filter for duplicate scans.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DedupType {
    /// Every file type.
    #[default]
    All,
    /// Photos & raster/vector images.
    Images,
    /// Design & print files (`psd`, `psb`, `ai`, `cdr`, `eps`, `svg`, `indd`, `fig`, `sketch`).
    Design,
    /// Videos.
    Videos,
    /// Documents (`pdf`, Office, text, Markdown).
    Documents,
    /// Compressed archives.
    Archives,
}

impl DedupType {
    /// All filter categories in UI order.
    pub const ALL: [Self; 6] = [
        Self::All,
        Self::Images,
        Self::Design,
        Self::Videos,
        Self::Documents,
        Self::Archives,
    ];

    /// Whether a file named `name` matches this category.
    #[must_use]
    pub fn matches(self, name: &str) -> bool {
        if self == Self::All {
            return true;
        }
        let ext = name
            .rsplit_once('.')
            .map_or("", |(_, e)| e)
            .to_ascii_lowercase();
        match self {
            Self::All => true,
            Self::Images => matches!(
                arke_core::filetype::kind_for_extension(&ext),
                arke_core::filetype::FileKind::Image
            ),
            Self::Design => matches!(
                ext.as_str(),
                "psd"
                    | "psb"
                    | "ai"
                    | "cdr"
                    | "eps"
                    | "svg"
                    | "indd"
                    | "fig"
                    | "sketch"
                    | "afdesign"
                    | "afphoto"
            ),
            Self::Videos => matches!(
                arke_core::filetype::kind_for_extension(&ext),
                arke_core::filetype::FileKind::Video
            ),
            Self::Documents => matches!(
                arke_core::filetype::kind_for_extension(&ext),
                arke_core::filetype::FileKind::Pdf
                    | arke_core::filetype::FileKind::Document
                    | arke_core::filetype::FileKind::Spreadsheet
                    | arke_core::filetype::FileKind::Presentation
                    | arke_core::filetype::FileKind::Text
            ),
            Self::Archives => matches!(
                arke_core::filetype::kind_for_extension(&ext),
                arke_core::filetype::FileKind::Archive
            ),
        }
    }
}

/// Configuration for one duplicate scan.
#[derive(Clone, Debug)]
pub struct DedupConfig {
    /// Folders or drives to scan together.
    pub roots: Vec<PathBuf>,
    /// Minimum byte size to consider (files smaller than this are skipped; 0-byte files are always
    /// skipped).
    pub min_size: u64,
    /// Optional file category filter.
    pub file_type: DedupType,
    /// Whether to skip hidden files and folders (names starting with `.` or Windows hidden).
    pub skip_hidden: bool,
}

impl Default for DedupConfig {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            min_size: 1024,
            file_type: DedupType::All,
            skip_hidden: true,
        }
    }
}

/// Active stage of a running duplicate scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DedupPhase {
    /// Walking roots and grouping files by exact byte size.
    Scanning,
    /// Computing sampled BLAKE3 hashes on size-colliding candidates.
    Sampling,
    /// Computing full-byte BLAKE3 hashes to verify exact duplicates.
    Verifying,
    /// Scan finished.
    Done,
}

/// Live progress snapshot sent from the background scan thread.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DedupProgress {
    /// Current phase.
    pub phase: Option<DedupPhase>,
    /// Total files examined during directory walk.
    pub scanned_files: u64,
    /// Number of candidate files sharing a size with at least one other file.
    pub candidates: u64,
    /// Number of files hashed so far in sampling/verification.
    pub hashed_files: u64,
    /// Number of verified duplicate groups found so far.
    pub groups_found: usize,
    /// Bytes reclaimable if one copy per group is kept.
    pub reclaimable_bytes: u64,
}

/// One file inside a verified duplicate group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DupFile {
    /// Full path on disk.
    pub path: PathBuf,
    /// File size in bytes.
    pub size: u64,
    /// Last-modified Unix timestamp in seconds (0 if unknown).
    pub modified: i64,
}

/// A set of two or more files with identical byte content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DupGroup {
    /// Full-file 256-bit BLAKE3 digest.
    pub hash: [u8; 32],
    /// Byte size of each file in the group.
    pub size: u64,
    /// Verified identical files (always `len() >= 2`).
    pub files: Vec<DupFile>,
}

impl DupGroup {
    /// Bytes that would be freed by keeping exactly one copy from this group.
    #[must_use]
    pub fn reclaimable_bytes(&self) -> u64 {
        let extra = self.files.len().saturating_sub(1) as u64;
        self.size.saturating_mul(extra)
    }
}

/// Rule used to automatically pick which single copy to keep in each duplicate group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeepRule {
    /// Keep the file with the newest modification timestamp.
    Newest,
    /// Keep the file with the oldest modification timestamp.
    Oldest,
    /// Keep the file with the shortest path (fewest characters).
    ShortestPath,
    /// Prefer keeping a file located inside `folder` (falls back to `Newest` if none match).
    InFolder(PathBuf),
}

fn is_hidden_entry(name: &str, meta: &std::fs::Metadata) -> bool {
    if name.starts_with('.') {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
        (meta.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM)) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

fn is_cloud_placeholder_meta(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const RECALL_ON_OPEN: u32 = 0x0004_0000;
        const RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
        const OFFLINE: u32 = 0x0000_1000;
        (meta.file_attributes() & (RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS | OFFLINE)) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

/// Reads up to `buf.len()` bytes from `file`, looping past short reads until full or EOF.
fn read_up_to(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

/// Computes Stage 2 hash using a caller-owned scratch buffer.
///
/// For files `<= 48 KiB` (`SAMPLE_WINDOW * 3`), this hashes the entire file directly and returns
/// `(digest, true)` so Stage 3 skips re-reading those files completely. For larger files it hashes
/// size + `3 × 16 KiB` (head, middle, tail) and returns `(sample, false)`.
fn sample_hash_with_buf(
    path: &Path,
    size: u64,
    buf: &mut [u8],
) -> std::io::Result<([u8; 32], bool)> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    if size <= SAMPLE_WINDOW * 3 {
        loop {
            let n = file.read(buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        return Ok((*hasher.finalize().as_bytes(), true));
    }
    let window = usize::try_from(SAMPLE_WINDOW).unwrap_or(16 * 1024);
    let slice = &mut buf[..window];
    hasher.update(&size.to_le_bytes());
    // Head
    let n = read_up_to(&mut file, slice)?;
    hasher.update(&slice[..n]);
    // Middle
    let mid = (size / 2).saturating_sub(SAMPLE_WINDOW / 2);
    file.seek(SeekFrom::Start(mid))?;
    let n = read_up_to(&mut file, slice)?;
    hasher.update(&slice[..n]);
    // Tail
    let tail = size.saturating_sub(SAMPLE_WINDOW);
    file.seek(SeekFrom::Start(tail))?;
    let n = read_up_to(&mut file, slice)?;
    hasher.update(&slice[..n]);
    Ok((*hasher.finalize().as_bytes(), false))
}

/// Computes the full-file BLAKE3 hash reusing `buf`, aborting early if `cancel` becomes true.
fn full_hash_with_buf(
    path: &Path,
    buf: &mut [u8],
    cancel: &AtomicBool,
) -> std::io::Result<Option<[u8; 32]>> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let n = file.read(buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(Some(*hasher.finalize().as_bytes()))
}

fn worker_count() -> usize {
    std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .clamp(2, 8)
}

/// Drops hardlinks pointing to the same physical file on disk (`(volume, file_index)`), keeping
/// one representative per physical inode so deleting a hardlink never reports fake reclaimed space.
fn collapse_hardlinks(
    files: Vec<DupFile>,
    file_id: &(dyn Fn(&Path) -> Option<(u64, u64)> + Sync),
) -> Vec<DupFile> {
    if files.len() < 2 {
        return files;
    }
    let mut seen_ids: HashSet<(u64, u64)> = HashSet::with_capacity(files.len());
    let mut out = Vec::with_capacity(files.len());
    for file in files {
        if let Some(id) = file_id(&file.path)
            && !seen_ids.insert(id)
        {
            continue;
        }
        out.push(file);
    }
    out
}

fn walk_candidates(
    config: &DedupConfig,
    cancel: &AtomicBool,
    is_placeholder: &dyn Fn(&Path) -> bool,
    file_id: &(dyn Fn(&Path) -> Option<(u64, u64)> + Sync),
    progress: &mut DedupProgress,
    on_progress: &mut dyn FnMut(DedupProgress),
) -> HashMap<u64, Vec<DupFile>> {
    let min_size = config.min_size.max(1);
    let mut by_size: HashMap<u64, Vec<DupFile>> = HashMap::new();
    let mut seen_paths = HashSet::new();
    let mut stack: Vec<PathBuf> = config.roots.clone();

    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if is_symlink_or_junction(&ft) {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if ft.is_dir() {
                if arke_core::index::is_skipped_dir(&name_str) {
                    continue;
                }
                if config.skip_hidden
                    && (name_str.starts_with('.')
                        || entry
                            .metadata()
                            .is_ok_and(|m| is_hidden_entry(&name_str, &m)))
                {
                    continue;
                }
                stack.push(entry.path());
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            progress.scanned_files += 1;
            if progress.scanned_files.is_multiple_of(256) {
                on_progress(*progress);
            }
            if !config.file_type.matches(&name_str) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if config.skip_hidden && is_hidden_entry(&name_str, &meta) {
                continue;
            }
            let size = meta.len();
            if size < min_size || is_cloud_placeholder_meta(&meta) {
                continue;
            }
            let path = entry.path();
            if is_placeholder(&path) || !seen_paths.insert(normalize_path(&path)) {
                continue;
            }
            by_size.entry(size).or_default().push(DupFile {
                path,
                size,
                modified: modified_unix(&meta),
            });
        }
    }
    let mut filtered = HashMap::new();
    for (size, files) in by_size {
        if files.len() < 2 {
            continue;
        }
        let unique = collapse_hardlinks(files, file_id);
        if unique.len() >= 2 {
            filtered.insert(size, unique);
        }
    }
    filtered
}

fn parallel_stage2(
    candidates: &[DupFile],
    cancel: &AtomicBool,
    hashed_counter: &AtomicU64,
) -> Vec<(u64, [u8; 32], bool, DupFile)> {
    let next = AtomicUsize::new(0);
    let threads = worker_count().min(candidates.len().max(1));
    std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            handles.push(s.spawn(|| {
                let mut buf = vec![0u8; usize::try_from(SAMPLE_WINDOW).unwrap_or(16 * 1024)];
                let mut local = Vec::new();
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let ix = next.fetch_add(1, Ordering::Relaxed);
                    let Some(file) = candidates.get(ix) else {
                        break;
                    };
                    hashed_counter.fetch_add(1, Ordering::Relaxed);
                    if let Ok((digest, is_full)) =
                        sample_hash_with_buf(&file.path, file.size, &mut buf)
                    {
                        local.push((file.size, digest, is_full, file.clone()));
                    }
                }
                local
            }));
        }
        let mut out = Vec::with_capacity(candidates.len());
        for h in handles {
            if let Ok(part) = h.join() {
                out.extend(part);
            }
        }
        out
    })
}

fn parallel_stage3(
    candidates: &[DupFile],
    cancel: &AtomicBool,
    hashed_counter: &AtomicU64,
) -> Vec<(u64, [u8; 32], DupFile)> {
    let next = AtomicUsize::new(0);
    let threads = worker_count().min(candidates.len().max(1));
    std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            handles.push(s.spawn(|| {
                let mut buf = vec![0u8; FULL_BUF_SIZE];
                let mut local = Vec::new();
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let ix = next.fetch_add(1, Ordering::Relaxed);
                    let Some(file) = candidates.get(ix) else {
                        break;
                    };
                    hashed_counter.fetch_add(1, Ordering::Relaxed);
                    if let Ok(Some(digest)) = full_hash_with_buf(&file.path, &mut buf, cancel) {
                        local.push((file.size, digest, file.clone()));
                    }
                }
                local
            }));
        }
        let mut out = Vec::with_capacity(candidates.len());
        for h in handles {
            if let Ok(part) = h.join() {
                out.extend(part);
            }
        }
        out
    })
}

/// Runs the 3-stage parallel BLAKE3 duplicate scan synchronously (call from a background thread).
///
/// Results are sorted by largest reclaimable space first.
pub fn scan_duplicates(
    config: &DedupConfig,
    cancel: &AtomicBool,
    is_placeholder: &(dyn Fn(&Path) -> bool + Sync),
    file_id: &(dyn Fn(&Path) -> Option<(u64, u64)> + Sync),
    on_progress: &mut dyn FnMut(DedupProgress),
) -> Vec<DupGroup> {
    let mut progress = DedupProgress {
        phase: Some(DedupPhase::Scanning),
        ..DedupProgress::default()
    };
    on_progress(progress);

    let by_size = walk_candidates(
        config,
        cancel,
        is_placeholder,
        file_id,
        &mut progress,
        on_progress,
    );
    if cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }

    let stage2_input: Vec<DupFile> = by_size.into_values().flatten().collect();
    progress.candidates = stage2_input.len() as u64;
    progress.phase = Some(DedupPhase::Sampling);
    on_progress(progress);

    // Stage 2: Parallel sampled BLAKE3 (and direct full hash for files <= 48 KiB).
    let hashed2 = AtomicU64::new(0);
    let stage2_out = parallel_stage2(&stage2_input, cancel, &hashed2);
    progress.hashed_files = hashed2.load(Ordering::Relaxed);
    if cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }

    let mut verified_small: HashMap<(u64, [u8; 32]), Vec<DupFile>> = HashMap::new();
    let mut by_sample: HashMap<(u64, [u8; 32]), Vec<DupFile>> = HashMap::new();
    for (size, digest, is_full, file) in stage2_out {
        if is_full {
            verified_small.entry((size, digest)).or_default().push(file);
        } else {
            by_sample.entry((size, digest)).or_default().push(file);
        }
    }
    by_sample.retain(|_, files| files.len() >= 2);

    let mut groups: Vec<DupGroup> = Vec::new();
    for ((size, hash), mut files) in verified_small {
        if files.len() >= 2 {
            files.sort_by(|a, b| a.path.cmp(&b.path));
            let group = DupGroup { hash, size, files };
            progress.reclaimable_bytes += group.reclaimable_bytes();
            groups.push(group);
        }
    }

    // Stage 3: Parallel full-byte BLAKE3 verification on remaining large-file collisions.
    let stage3_input: Vec<DupFile> = by_sample.into_values().flatten().collect();
    progress.phase = Some(DedupPhase::Verifying);
    progress.hashed_files = 0;
    progress.groups_found = groups.len();
    on_progress(progress);

    if !stage3_input.is_empty() {
        let hashed3 = AtomicU64::new(0);
        let stage3_out = parallel_stage3(&stage3_input, cancel, &hashed3);
        progress.hashed_files = hashed3.load(Ordering::Relaxed);
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let mut by_full: HashMap<(u64, [u8; 32]), Vec<DupFile>> = HashMap::new();
        for (size, digest, file) in stage3_out {
            by_full.entry((size, digest)).or_default().push(file);
        }
        for ((size, hash), mut files) in by_full {
            if files.len() >= 2 {
                files.sort_by(|a, b| a.path.cmp(&b.path));
                let group = DupGroup { hash, size, files };
                progress.reclaimable_bytes += group.reclaimable_bytes();
                groups.push(group);
            }
        }
    }

    groups.sort_by(|a, b| {
        b.reclaimable_bytes()
            .cmp(&a.reclaimable_bytes())
            .then_with(|| b.size.cmp(&a.size))
    });
    progress.groups_found = groups.len();
    progress.phase = Some(DedupPhase::Done);
    on_progress(progress);
    groups
}

/// Picks which files to mark for deletion under `rule`.
///
/// Safety invariant: for every group, at least one file is ALWAYS kept (never marked for
/// deletion).
#[must_use]
pub fn select_deletions(groups: &[DupGroup], rule: &KeepRule) -> Vec<PathBuf> {
    let mut delete = Vec::new();
    for group in groups {
        if group.files.len() < 2 {
            continue;
        }
        let keep_ix = pick_keep_index(&group.files, rule);
        for (ix, file) in group.files.iter().enumerate() {
            if ix != keep_ix {
                delete.push(file.path.clone());
            }
        }
    }
    delete
}

fn pick_keep_index(files: &[DupFile], rule: &KeepRule) -> usize {
    match rule {
        KeepRule::Newest => files
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| {
                a.modified
                    .cmp(&b.modified)
                    .then_with(|| b.path.cmp(&a.path))
            })
            .map_or(0, |(i, _)| i),
        KeepRule::Oldest => files
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                a.modified
                    .cmp(&b.modified)
                    .then_with(|| a.path.cmp(&b.path))
            })
            .map_or(0, |(i, _)| i),
        KeepRule::ShortestPath => files
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                a.path
                    .as_os_str()
                    .len()
                    .cmp(&b.path.as_os_str().len())
                    .then_with(|| a.path.cmp(&b.path))
            })
            .map_or(0, |(i, _)| i),
        KeepRule::InFolder(folder) => {
            let prefix = normalize_path(folder);
            files
                .iter()
                .enumerate()
                .find(|(_, f)| {
                    let norm = normalize_path(&f.path);
                    norm == prefix
                        || norm.starts_with(&format!("{prefix}\\"))
                        || norm.starts_with(&format!("{prefix}/"))
                })
                .map_or_else(|| pick_keep_index(files, &KeepRule::Newest), |(i, _)| i)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_stage_blake3_finds_true_duplicates_and_rejects_false_positives() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a.bin");
        let b = tmp.path().join("sub").join("b_copy.bin");
        let diff_mid = tmp.path().join("same_ends_diff_mid.bin");
        let placeholder = tmp.path().join("cloud_only.bin");
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();

        // 100 KiB payload so sampled middle & full hash both exercise all 3 windows.
        let mut payload = vec![0x42u8; 100 * 1024];
        std::fs::write(&a, &payload).unwrap();
        std::fs::write(&b, &payload).unwrap();
        std::fs::write(&placeholder, &payload).unwrap();

        // Identical size, head, middle window, tail — only byte at offset 20_000 differs!
        payload[20_000] = 0x99;
        std::fs::write(&diff_mid, &payload).unwrap();

        let cancel = AtomicBool::new(false);
        let config = DedupConfig {
            roots: vec![tmp.path().to_path_buf()],
            min_size: 1024,
            file_type: DedupType::All,
            skip_hidden: true,
        };
        let groups = scan_duplicates(
            &config,
            &cancel,
            &|p| p == placeholder,
            &|_| None,
            &mut |_| {},
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].files.len(), 2);
        assert_eq!(groups[0].reclaimable_bytes(), 100 * 1024);

        // Safety invariant: every KeepRule deletes strictly n - 1 files per group.
        for rule in [
            KeepRule::Newest,
            KeepRule::Oldest,
            KeepRule::ShortestPath,
            KeepRule::InFolder(tmp.path().join("sub")),
        ] {
            let del = select_deletions(&groups, &rule);
            assert_eq!(del.len(), 1);
        }
        let del_keep_sub = select_deletions(&groups, &KeepRule::InFolder(tmp.path().join("sub")));
        assert_eq!(del_keep_sub, vec![a]);
    }

    #[test]
    fn small_files_single_pass_and_hardlinks_excluded() {
        let tmp = tempfile::tempdir().unwrap();
        let small_a = tmp.path().join("small_a.txt");
        let small_b = tmp.path().join("small_b.txt");
        let hard_a = tmp.path().join("hard_a.dat");
        let hard_b = tmp.path().join("hard_b.dat");
        let small_payload = vec![b'x'; 4096];
        let hard_payload = vec![b'y'; 8192];
        std::fs::write(&small_a, &small_payload).unwrap();
        std::fs::write(&small_b, &small_payload).unwrap();
        std::fs::write(&hard_a, &hard_payload).unwrap();
        std::fs::write(&hard_b, &hard_payload).unwrap();

        let cancel = AtomicBool::new(false);
        let config = DedupConfig {
            roots: vec![tmp.path().to_path_buf()],
            min_size: 1024,
            file_type: DedupType::All,
            skip_hidden: true,
        };
        // Simulate hard_a and hard_b sharing the same physical inode (1, 999).
        let groups = scan_duplicates(
            &config,
            &cancel,
            &|_| false,
            &|p| {
                if p == hard_a || p == hard_b {
                    Some((1, 999))
                } else {
                    None
                }
            },
            &mut |_| {},
        );
        assert_eq!(groups.len(), 1, "hardlink pair must not be reported");
        assert_eq!(groups[0].size, 4096);
        assert_eq!(groups[0].files.len(), 2);
    }
}
