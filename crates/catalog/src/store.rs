// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Persistent user catalog: cross-folder color tags, per-file notes, manual collections, and
//! smart saved-query folders (`%APPDATA%\Arke\catalog.json`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Monotonic counter for atomic temp file names so rapid concurrent saves never collide.
static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Current on-disk JSON schema version for `catalog.json`.
pub const CATALOG_VERSION: u32 = 1;

/// Unique identifier for a user-defined tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TagId(pub u32);

/// Unique identifier for a manual collection or smart folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CollectionId(pub u32);

/// Fixed semantic color palette for tags and collections (mapped to theme tokens in `arke-ui`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TagColor {
    /// Crimson / coral red.
    Red,
    /// Warm orange.
    Orange,
    /// Golden amber / yellow.
    Amber,
    /// Emerald green.
    Green,
    /// Teal / cyan.
    Teal,
    /// Cobalt blue.
    #[default]
    Blue,
    /// Violet / purple.
    Purple,
    /// Neutral slate gray.
    Gray,
}

impl TagColor {
    /// All palette colors in display order.
    pub const ALL: [Self; 8] = [
        Self::Red,
        Self::Orange,
        Self::Amber,
        Self::Green,
        Self::Teal,
        Self::Blue,
        Self::Purple,
        Self::Gray,
    ];

    /// Short lowercase identifier used in locale keys (`catalog.color.<key>`).
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Red => "red",
            Self::Orange => "orange",
            Self::Amber => "amber",
            Self::Green => "green",
            Self::Teal => "teal",
            Self::Blue => "blue",
            Self::Purple => "purple",
            Self::Gray => "gray",
        }
    }
}

/// Compact zero-allocation badge summary for a file list row (at most 3 tag dot colors, overflow
/// count, and whether a note is attached).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadgeSummary {
    /// First up to `shown` tag colors in display order.
    pub colors: [TagColor; 3],
    /// Number of valid entries in `colors` (`0..=3`).
    pub shown: u8,
    /// Additional tags beyond the first 3.
    pub extra: u16,
    /// Whether the item has a non-empty user note.
    pub has_note: bool,
}

/// Definition of a color tag.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagDef {
    /// Stable numeric id.
    pub id: TagId,
    /// User-visible tag label.
    pub name: String,
    /// Semantic color token.
    pub color: TagColor,
}

/// Metadata attached to one normalized path.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemMeta {
    /// Original display path preserved for cross-folder listing.
    #[serde(default)]
    pub path: PathBuf,
    /// Tags applied to this item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<TagId>,
    /// Optional user note/description for this item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Unix timestamp (seconds) of the last update.
    #[serde(default)]
    pub updated_at: i64,
}

impl ItemMeta {
    /// Whether this record carries no tags and no note (safe to prune).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty() && self.note.as_deref().is_none_or(|n| n.trim().is_empty())
    }
}

/// Where a smart folder evaluates its query.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SmartScope {
    /// Search across all indexed local drives (and catalog metadata).
    #[default]
    AllDrives,
    /// Restrict results to files/folders within `path`.
    Folder {
        /// Root folder path.
        path: PathBuf,
    },
}

/// Collection backing: explicit list of paths or a saved dynamic query.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum CollectionKind {
    /// User-curated list of file/folder paths across any drives.
    Manual {
        /// Member paths in display order.
        #[serde(default)]
        items: Vec<PathBuf>,
    },
    /// Dynamic virtual folder backed by an Arke search query string.
    Smart {
        /// Query in Arke's search syntax (`ext:`, `type:`, `size:`, `dm:`, `tag:`, `note:`).
        query: String,
        /// Search scope.
        #[serde(default)]
        scope: SmartScope,
    },
}

/// Definition of a manual collection or smart folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionDef {
    /// Stable numeric id.
    pub id: CollectionId,
    /// User-visible name.
    pub name: String,
    /// Accent color in the sidebar.
    pub color: TagColor,
    /// Manual members or dynamic smart query.
    pub kind: CollectionKind,
}

/// Errors returned while reading or saving the catalog file.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    /// Underlying filesystem error.
    #[error("catalog I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON parse or serialization error.
    #[error("catalog format error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Full persisted user catalog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogData {
    /// Schema version (currently [`CATALOG_VERSION`]).
    #[serde(default = "default_version")]
    pub version: u32,
    /// Next tag id to allocate.
    #[serde(default = "default_next_id")]
    pub next_tag_id: u32,
    /// Next collection id to allocate.
    #[serde(default = "default_next_id")]
    pub next_collection_id: u32,
    /// Defined color tags in display order.
    #[serde(default)]
    pub tags: Vec<TagDef>,
    /// Per-item metadata keyed by [`normalize_path`].
    #[serde(default)]
    pub items: BTreeMap<String, ItemMeta>,
    /// Defined manual collections and smart folders in display order.
    #[serde(default)]
    pub collections: Vec<CollectionDef>,
    /// Cached per-tag item counts kept in sync with `items` so sidebar renders are O(1) per tag.
    #[serde(skip)]
    tag_counts: HashMap<TagId, usize>,
}

const fn default_version() -> u32 {
    CATALOG_VERSION
}

const fn default_next_id() -> u32 {
    1
}

impl Default for CatalogData {
    fn default() -> Self {
        Self {
            version: CATALOG_VERSION,
            next_tag_id: 1,
            next_collection_id: 1,
            tags: Vec::new(),
            items: BTreeMap::new(),
            collections: Vec::new(),
            tag_counts: HashMap::new(),
        }
    }
}

/// Current Unix timestamp in seconds.
#[must_use]
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Modified timestamp of `meta` as Unix seconds (`0` when unavailable).
#[must_use]
pub fn modified_unix(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Splits a path into `(display_name, parent_display)` for list rows and headers.
#[must_use]
pub fn split_display_path(path: &Path) -> (String, String) {
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let parent = path.parent().map_or_default(|p| p.display().to_string());
    (name, parent)
}

/// Normalizes a filesystem path into a canonical lookup key.
///
/// Strips Windows verbatim prefixes (`\\?\`, `\\?\UNC\`), collapses trailing slashes (keeping
/// drive roots like `c:\`), and folds ASCII/Unicode case on Windows.
#[must_use]
pub fn normalize_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.into_owned()
    };
    #[cfg(windows)]
    let mut s = stripped.replace('/', r"\").to_lowercase();
    #[cfg(not(windows))]
    let mut s = stripped;

    let sep = if cfg!(windows) { '\\' } else { '/' };
    while s.len() > 1 && s.ends_with(sep) {
        // Keep drive roots such as `c:\` intact.
        if cfg!(windows) && s.len() == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        s.pop();
    }
    s
}

/// Returns a clean display `PathBuf` without `\\?\` verbatim prefixes.
#[must_use]
pub fn clean_display_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Writes `bytes` to `path` atomically through a sibling temp file.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("catalog");
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        "{file_name}.tmp.{}.{stamp}.{seq}",
        std::process::id()
    ));
    std::fs::write(&tmp, bytes)?;
    if let Err(err) = std::fs::rename(&tmp, path) {
        // On Windows, `rename` over an existing file can fail if a concurrent reader holds it;
        // retry via remove + rename on Windows, preserving atomicity for normal cases.
        #[cfg(windows)]
        {
            if path.exists()
                && std::fs::remove_file(path).is_ok()
                && std::fs::rename(&tmp, path).is_ok()
            {
                return Ok(());
            }
        }
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

impl CatalogData {
    /// Loads `catalog.json` from `path`; returns an empty default catalog if the file does not
    /// exist yet.
    pub fn load(path: &Path) -> Result<Self, CatalogError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(CatalogError::Io(err)),
        };
        let mut data: Self = serde_json::from_str(&text)?;
        data.repair_invariants();
        Ok(data)
    }

    /// Saves the catalog atomically to `path`.
    pub fn save_atomic(&self, path: &Path) -> Result<(), CatalogError> {
        let json = serde_json::to_vec_pretty(self)?;
        write_atomic(path, &json)?;
        Ok(())
    }

    /// Repairs next-id counters and strips dangling tag ids after deserialization.
    fn repair_invariants(&mut self) {
        let max_tag = self.tags.iter().map(|t| t.id.0).max().unwrap_or(0);
        self.next_tag_id = self.next_tag_id.max(max_tag.saturating_add(1)).max(1);
        let max_col = self.collections.iter().map(|c| c.id.0).max().unwrap_or(0);
        self.next_collection_id = self
            .next_collection_id
            .max(max_col.saturating_add(1))
            .max(1);
        let valid: HashSet<TagId> = self.tags.iter().map(|t| t.id).collect();
        self.items.retain(|key, meta| {
            if meta.path.as_os_str().is_empty() {
                meta.path = PathBuf::from(key);
            }
            meta.tags.retain(|id| valid.contains(id));
            !meta.is_empty()
        });
        self.rebuild_tag_counts();
    }

    fn rebuild_tag_counts(&mut self) {
        self.tag_counts.clear();
        for meta in self.items.values() {
            for &id in &meta.tags {
                *self.tag_counts.entry(id).or_insert(0) += 1;
            }
        }
    }

    /// Whether any item carries a tag or a note (fast path for untagged renders).
    #[must_use]
    pub fn has_any_metadata(&self) -> bool {
        !self.items.is_empty()
    }

    /// Looks up a tag definition by id.
    #[must_use]
    pub fn tag(&self, id: TagId) -> Option<&TagDef> {
        self.tags.iter().find(|t| t.id == id)
    }

    /// Creates a new tag unless an identical name (case-insensitive) already exists.
    pub fn create_tag(&mut self, name: &str, color: TagColor) -> Option<TagDef> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(existing) = self
            .tags
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(trimmed))
        {
            return Some(existing.clone());
        }
        let def = TagDef {
            id: TagId(self.next_tag_id),
            name: trimmed.to_owned(),
            color,
        };
        self.next_tag_id = self.next_tag_id.saturating_add(1);
        self.tags.push(def.clone());
        Some(def)
    }

    /// Renames `id` if the new name is non-empty and not used by another tag.
    pub fn rename_tag(&mut self, id: TagId, name: &str) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || self
                .tags
                .iter()
                .any(|t| t.id != id && t.name.eq_ignore_ascii_case(trimmed))
        {
            return false;
        }
        let Some(tag) = self.tags.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        if tag.name == trimmed {
            return false;
        }
        trimmed.clone_into(&mut tag.name);
        true
    }

    /// Changes the color of tag `id`.
    pub fn recolor_tag(&mut self, id: TagId, color: TagColor) -> bool {
        let Some(tag) = self.tags.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        if tag.color == color {
            return false;
        }
        tag.color = color;
        true
    }

    /// Deletes tag `id` and removes it from all tagged items.
    pub fn delete_tag(&mut self, id: TagId) -> bool {
        let before = self.tags.len();
        self.tags.retain(|t| t.id != id);
        if self.tags.len() == before {
            return false;
        }
        self.items.retain(|_, meta| {
            meta.tags.retain(|t| *t != id);
            !meta.is_empty()
        });
        self.tag_counts.remove(&id);
        true
    }

    /// Adds tag `id` to `path`; returns `true` if modified.
    pub fn add_tag(&mut self, path: &Path, id: TagId) -> bool {
        if self.tag(id).is_none() {
            return false;
        }
        let key = normalize_path(path);
        let entry = self.items.entry(key).or_insert_with(|| ItemMeta {
            path: clean_display_path(path),
            tags: Vec::new(),
            note: None,
            updated_at: now_unix(),
        });
        if entry.tags.contains(&id) {
            return false;
        }
        entry.tags.push(id);
        entry.updated_at = now_unix();
        *self.tag_counts.entry(id).or_insert(0) += 1;
        true
    }

    /// Removes tag `id` from `path`; returns `true` if modified.
    pub fn remove_tag(&mut self, path: &Path, id: TagId) -> bool {
        let key = normalize_path(path);
        let Some(entry) = self.items.get_mut(&key) else {
            return false;
        };
        let before = entry.tags.len();
        entry.tags.retain(|t| *t != id);
        if entry.tags.len() == before {
            return false;
        }
        entry.updated_at = now_unix();
        if entry.is_empty() {
            self.items.remove(&key);
        }
        if let Some(count) = self.tag_counts.get_mut(&id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.tag_counts.remove(&id);
            }
        }
        true
    }

    /// Toggles tag `id` on `path`; returns `true` if the tag is now applied.
    pub fn toggle_tag(&mut self, path: &Path, id: TagId) -> bool {
        if self.has_tag(path, id) {
            let _ = self.remove_tag(path, id);
            false
        } else {
            self.add_tag(path, id)
        }
    }

    /// Whether `path` currently carries tag `id`.
    #[must_use]
    pub fn has_tag(&self, path: &Path, id: TagId) -> bool {
        let key = normalize_path(path);
        self.items
            .get(&key)
            .is_some_and(|meta| meta.tags.contains(&id))
    }

    /// Sets or clears the user note on `path`; returns `true` if modified.
    pub fn set_note(&mut self, path: &Path, note: Option<&str>) -> bool {
        let cleaned = note
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(ToOwned::to_owned);
        let key = normalize_path(path);
        if cleaned.is_none() {
            let Some(entry) = self.items.get_mut(&key) else {
                return false;
            };
            if entry.note.is_none() {
                return false;
            }
            entry.note = None;
            entry.updated_at = now_unix();
            if entry.is_empty() {
                self.items.remove(&key);
            }
            return true;
        }
        let entry = self.items.entry(key).or_insert_with(|| ItemMeta {
            path: clean_display_path(path),
            tags: Vec::new(),
            note: None,
            updated_at: now_unix(),
        });
        if entry.note == cleaned {
            return false;
        }
        entry.note = cleaned;
        entry.updated_at = now_unix();
        true
    }

    /// Tags applied to `path` in definition order.
    #[must_use]
    pub fn tags_for(&self, path: &Path) -> Vec<TagDef> {
        let key = normalize_path(path);
        let Some(meta) = self.items.get(&key) else {
            return Vec::new();
        };
        meta.tags
            .iter()
            .filter_map(|id| self.tag(*id).cloned())
            .collect()
    }

    /// User note attached to `path`, if any.
    #[must_use]
    pub fn note_for(&self, path: &Path) -> Option<&str> {
        let key = normalize_path(path);
        self.items.get(&key).and_then(|m| m.note.as_deref())
    }

    /// Single-lookup, zero-allocation badge summary (tag dot colors + note flag) for file-list
    /// rendering hot paths.
    #[must_use]
    pub fn badge_summary(&self, path: &Path) -> Option<BadgeSummary> {
        if self.items.is_empty() {
            return None;
        }
        let key = normalize_path(path);
        let meta = self.items.get(&key)?;
        let has_note = meta.note.as_deref().is_some_and(|n| !n.is_empty());
        let mut colors = [TagColor::Blue; 3];
        let mut shown = 0usize;
        let mut total_tags = 0usize;
        for &id in &meta.tags {
            if let Some(tag) = self.tag(id) {
                if shown < 3 {
                    colors[shown] = tag.color;
                    shown += 1;
                }
                total_tags += 1;
            }
        }
        if total_tags == 0 && !has_note {
            return None;
        }
        Some(BadgeSummary {
            colors,
            shown: u8::try_from(shown).unwrap_or(3),
            extra: u16::try_from(total_tags.saturating_sub(3)).unwrap_or(u16::MAX),
            has_note,
        })
    }

    /// Number of items carrying tag `id` in O(1).
    #[must_use]
    pub fn tag_count(&self, id: TagId) -> usize {
        self.tag_counts.get(&id).copied().unwrap_or(0)
    }

    /// All item paths carrying tag `id`, newest-updated first.
    #[must_use]
    pub fn items_with_tag(&self, id: TagId) -> Vec<PathBuf> {
        let mut rows: Vec<(i64, PathBuf)> = self
            .items
            .values()
            .filter(|m| m.tags.contains(&id))
            .map(|m| (m.updated_at, m.path.clone()))
            .collect();
        rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        rows.into_iter().map(|(_, p)| p).collect()
    }

    /// All item paths that have a non-empty note, newest-updated first.
    #[must_use]
    pub fn items_with_notes(&self) -> Vec<(PathBuf, String)> {
        let mut rows: Vec<(i64, PathBuf, String)> = self
            .items
            .values()
            .filter_map(|m| Some((m.updated_at, m.path.clone(), m.note.clone()?)))
            .collect();
        rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        rows.into_iter().map(|(_, p, n)| (p, n)).collect()
    }

    /// Whether `path` satisfies all `tag:` filter terms (case-insensitive substring match against
    /// attached tag names; returns `true` when `filters` is empty).
    #[must_use]
    pub fn matches_tag_filters(&self, path: &Path, filters: &[String]) -> bool {
        if filters.is_empty() {
            return true;
        }
        let tags = self.tags_for(path);
        if tags.is_empty() {
            return false;
        }
        filters.iter().all(|wanted| {
            let needle = wanted.to_lowercase();
            tags.iter().any(|t| t.name.to_lowercase().contains(&needle))
        })
    }

    /// Whether `path`'s note contains `needle` (case-insensitive; returns `true` when `needle` is
    /// empty).
    #[must_use]
    pub fn matches_note_filter(&self, path: &Path, needle: &str) -> bool {
        let trimmed = needle.trim();
        if trimmed.is_empty() {
            return true;
        }
        let lower = trimmed.to_lowercase();
        self.note_for(path)
            .is_some_and(|n| n.to_lowercase().contains(&lower))
    }

    /// Looks up a collection definition by id.
    #[must_use]
    pub fn collection(&self, id: CollectionId) -> Option<&CollectionDef> {
        self.collections.iter().find(|c| c.id == id)
    }

    /// Creates a manual collection with optional initial items (deduplicated by normalized path).
    pub fn create_manual_collection(
        &mut self,
        name: &str,
        color: TagColor,
        items: Vec<PathBuf>,
    ) -> Option<CollectionDef> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut seen = HashSet::new();
        let mut unique = Vec::new();
        for p in items {
            let cleaned = clean_display_path(&p);
            if seen.insert(normalize_path(&cleaned)) {
                unique.push(cleaned);
            }
        }
        let def = CollectionDef {
            id: CollectionId(self.next_collection_id),
            name: trimmed.to_owned(),
            color,
            kind: CollectionKind::Manual { items: unique },
        };
        self.next_collection_id = self.next_collection_id.saturating_add(1);
        self.collections.push(def.clone());
        Some(def)
    }

    /// Creates a smart folder backed by a dynamic query string.
    pub fn create_smart_collection(
        &mut self,
        name: &str,
        color: TagColor,
        query: &str,
        scope: SmartScope,
    ) -> Option<CollectionDef> {
        let trimmed = name.trim();
        let q = query.trim();
        if trimmed.is_empty() || q.is_empty() {
            return None;
        }
        let def = CollectionDef {
            id: CollectionId(self.next_collection_id),
            name: trimmed.to_owned(),
            color,
            kind: CollectionKind::Smart {
                query: q.to_owned(),
                scope,
            },
        };
        self.next_collection_id = self.next_collection_id.saturating_add(1);
        self.collections.push(def.clone());
        Some(def)
    }

    /// Renames a collection.
    pub fn rename_collection(&mut self, id: CollectionId, name: &str) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return false;
        }
        let Some(col) = self.collections.iter_mut().find(|c| c.id == id) else {
            return false;
        };
        if col.name == trimmed {
            return false;
        }
        trimmed.clone_into(&mut col.name);
        true
    }

    /// Updates a smart folder's query and scope.
    pub fn update_smart_collection(
        &mut self,
        id: CollectionId,
        query: &str,
        scope: SmartScope,
    ) -> bool {
        let q = query.trim();
        if q.is_empty() {
            return false;
        }
        let Some(col) = self.collections.iter_mut().find(|c| c.id == id) else {
            return false;
        };
        let CollectionKind::Smart {
            query: cur_q,
            scope: cur_s,
        } = &mut col.kind
        else {
            return false;
        };
        if cur_q == q && *cur_s == scope {
            return false;
        }
        q.clone_into(cur_q);
        *cur_s = scope;
        true
    }

    /// Deletes a manual collection or smart folder (never deletes files on disk).
    pub fn delete_collection(&mut self, id: CollectionId) -> bool {
        let before = self.collections.len();
        self.collections.retain(|c| c.id != id);
        self.collections.len() != before
    }

    /// Adds paths to a manual collection (ignoring duplicates); returns count newly added.
    pub fn add_to_collection(&mut self, id: CollectionId, paths: &[PathBuf]) -> usize {
        let Some(col) = self.collections.iter_mut().find(|c| c.id == id) else {
            return 0;
        };
        let CollectionKind::Manual { items } = &mut col.kind else {
            return 0;
        };
        let mut seen: HashSet<String> = items.iter().map(|p| normalize_path(p)).collect();
        let mut added = 0;
        for p in paths {
            let cleaned = clean_display_path(p);
            if seen.insert(normalize_path(&cleaned)) {
                items.push(cleaned);
                added += 1;
            }
        }
        added
    }

    /// Removes paths from a manual collection; returns count removed.
    pub fn remove_from_collection(&mut self, id: CollectionId, paths: &[PathBuf]) -> usize {
        let Some(col) = self.collections.iter_mut().find(|c| c.id == id) else {
            return 0;
        };
        let CollectionKind::Manual { items } = &mut col.kind else {
            return 0;
        };
        let drop: HashSet<String> = paths.iter().map(|p| normalize_path(p)).collect();
        let before = items.len();
        items.retain(|p| !drop.contains(&normalize_path(p)));
        before - items.len()
    }

    /// Updates tags, notes, and collections when a file or folder is renamed/moved from `from` to
    /// `to`. Handles both exact path matches and descendants inside a moved folder.
    pub fn remap_path(&mut self, from: &Path, to: &Path) -> bool {
        let from_norm = normalize_path(from);
        let to_clean = clean_display_path(to);
        if from_norm == normalize_path(&to_clean) {
            return false;
        }
        let sep = if cfg!(windows) { '\\' } else { '/' };
        let prefix = if from_norm.ends_with(sep) {
            from_norm.clone()
        } else {
            format!("{from_norm}{sep}")
        };
        let from_clean = clean_display_path(from);
        let from_comps: Vec<String> = from_clean
            .components()
            .map(|c| {
                let s = c.as_os_str().to_string_lossy();
                if cfg!(windows) {
                    s.to_lowercase()
                } else {
                    s.into_owned()
                }
            })
            .collect();
        let rewrite = |p: &Path| -> Option<PathBuf> {
            let norm = normalize_path(p);
            if norm == from_norm {
                return Some(to_clean.clone());
            }
            if norm.starts_with(&prefix) {
                let raw = clean_display_path(p);
                let mut comps = raw.components();
                for expected in &from_comps {
                    let comp = comps.next()?;
                    let actual = comp.as_os_str().to_string_lossy();
                    let matches = if cfg!(windows) {
                        actual.to_lowercase() == *expected
                    } else {
                        actual == *expected
                    };
                    if !matches {
                        return None;
                    }
                }
                let mut rebuilt = to_clean.clone();
                for rest in comps {
                    rebuilt.push(rest.as_os_str());
                }
                return Some(rebuilt);
            }
            None
        };

        let mut changed = false;
        let moving_keys: Vec<String> = self
            .items
            .keys()
            .filter(|k| **k == from_norm || k.starts_with(&prefix))
            .cloned()
            .collect();
        for key in moving_keys {
            if let Some(mut meta) = self.items.remove(&key) {
                if let Some(new_path) = rewrite(&meta.path) {
                    let new_key = normalize_path(&new_path);
                    meta.path = new_path;
                    self.items.insert(new_key, meta);
                    changed = true;
                } else {
                    self.items.insert(key, meta);
                }
            }
        }
        for col in &mut self.collections {
            match &mut col.kind {
                CollectionKind::Manual { items } => {
                    for p in items.iter_mut() {
                        if let Some(new_path) = rewrite(p) {
                            *p = new_path;
                            changed = true;
                        }
                    }
                }
                CollectionKind::Smart {
                    scope: SmartScope::Folder { path },
                    ..
                } => {
                    if let Some(new_path) = rewrite(path) {
                        *path = new_path;
                        changed = true;
                    }
                }
                CollectionKind::Smart {
                    scope: SmartScope::AllDrives,
                    ..
                } => {}
            }
        }
        if changed {
            self.rebuild_tag_counts();
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_notes_collections_rename_and_persistence_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("catalog.json");

        let mut cat = CatalogData::load(&file).unwrap();
        assert!(!cat.has_any_metadata());

        let vip = cat.create_tag("Khách VIP", TagColor::Red).unwrap();
        let print = cat.create_tag("Đã in", TagColor::Green).unwrap();
        // Case-insensitive duplicate returns existing tag.
        assert_eq!(
            cat.create_tag("khách vip", TagColor::Blue).unwrap().id,
            vip.id
        );

        let folder = tmp.path().join("Orders");
        let psd = folder.join("Banner.psd");
        assert!(cat.toggle_tag(&psd, vip.id));
        assert!(cat.add_tag(&psd, print.id));
        assert!(cat.set_note(&psd, Some("In bạt 2x3m giao thứ 6")));
        assert_eq!(cat.tag_count(vip.id), 1);
        assert_eq!(cat.tags_for(&psd).len(), 2);
        assert_eq!(cat.note_for(&psd), Some("In bạt 2x3m giao thứ 6"));
        assert!(cat.matches_tag_filters(&psd, &["vip".into()]));
        assert!(!cat.matches_tag_filters(&psd, &["archive".into()]));
        assert!(cat.matches_note_filter(&psd, "2x3m"));

        let col = cat
            .create_manual_collection("Đơn tuần này", TagColor::Blue, vec![psd.clone()])
            .unwrap();
        let smart = cat
            .create_smart_collection(
                "PSD mới",
                TagColor::Purple,
                "ext:psd dm:7d",
                SmartScope::Folder {
                    path: folder.clone(),
                },
            )
            .unwrap();
        assert_eq!(cat.collections.len(), 2);

        // Renaming the parent folder remaps item tags, notes, manual items, and smart scope.
        let moved_folder = tmp.path().join("Orders_Done");
        let moved_psd = moved_folder.join("Banner.psd");
        assert!(cat.remap_path(&folder, &moved_folder));
        assert!(cat.tags_for(&psd).is_empty());
        assert_eq!(cat.tags_for(&moved_psd).len(), 2);
        assert_eq!(cat.note_for(&moved_psd), Some("In bạt 2x3m giao thứ 6"));
        if let CollectionKind::Manual { items } = &cat.collection(col.id).unwrap().kind {
            assert_eq!(items, std::slice::from_ref(&moved_psd));
        } else {
            panic!("expected manual collection");
        }
        if let CollectionKind::Smart {
            scope: SmartScope::Folder { path },
            ..
        } = &cat.collection(smart.id).unwrap().kind
        {
            assert_eq!(path, &moved_folder);
        } else {
            panic!("expected smart folder scope");
        }

        // Atomic save and reload round-trips cleanly.
        cat.save_atomic(&file).unwrap();
        let mut loaded = CatalogData::load(&file).unwrap();
        assert_eq!(loaded, cat);
        assert_eq!(loaded.tag_count(vip.id), 1);
        assert_eq!(loaded.tag_count(print.id), 1);
        let badge = loaded.badge_summary(&moved_psd).unwrap();
        assert_eq!(badge.shown, 2);
        assert_eq!(badge.extra, 0);
        assert!(badge.has_note);

        // Deleting a tag removes it from items; clearing note prunes empty metadata.
        assert!(loaded.delete_tag(vip.id));
        assert_eq!(loaded.tag_count(vip.id), 0);
        assert_eq!(loaded.tag_count(print.id), 1);
        assert_eq!(loaded.tags_for(&moved_psd).len(), 1);
        assert!(loaded.remove_tag(&moved_psd, print.id));
        assert_eq!(loaded.tag_count(print.id), 0);
        assert!(loaded.set_note(&moved_psd, Some("   ")));
        assert!(loaded.badge_summary(&moved_psd).is_none());
        assert!(!loaded.has_any_metadata());
    }
}
