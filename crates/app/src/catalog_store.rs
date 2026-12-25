// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! App-wide reactive catalog store: color tags, per-file notes, manual & smart collections, and
//! offline drive manifest + in-memory snapshot cache.
//!
//! Persists user tags/notes/collections to `%APPDATA%\Arke\catalog.json` and offline drive
//! snapshots under `%LOCALAPPDATA%\Arke\offline\` — all disk reads and debounced atomic writes run
//! on background threads, never on the GPUI UI thread.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;

use arke_catalog::offline::{
    OfflineError, OfflineManifest, OfflineSnapshot, OfflineVolume, VolumeId, delete_snapshot,
    load_manifest, load_snapshot,
};
use arke_catalog::store::{
    BadgeSummary, CatalogData, CollectionDef, CollectionId, SmartScope, TagColor,
};
use gpui::{App, AppContext as _, Context, Entity, Global, Task};

/// Debounce delay coalescing bursts of tag/note/collection edits into one atomic write.
const SAVE_DELAY: Duration = Duration::from_millis(350);

/// Default catalog path (`%APPDATA%\Arke\catalog.json`), next to settings and shelf.
pub(crate) fn default_path() -> Option<PathBuf> {
    crate::paths::roaming_file("catalog.json")
}

/// Default offline snapshots directory (`%LOCALAPPDATA%\Arke\offline`).
pub(crate) fn default_offline_dir() -> Option<PathBuf> {
    crate::paths::local_dir().map(|dir| dir.join("offline"))
}

/// Shared in-memory cache of decompressed offline snapshots keyed by `VolumeId` + `captured_at`,
/// preventing repeated disk reads and zlib decompressions on every Global Search keystroke.
pub(crate) type OfflineSnapshotCache = Arc<Mutex<HashMap<VolumeId, (i64, Arc<OfflineSnapshot>)>>>;

/// Loads an offline snapshot from `cache` when its `captured_at` matches `vol`, otherwise reads
/// and decompresses from disk once and stores the `Arc` in `cache`.
pub(crate) fn load_offline_snapshot_cached(
    cache: &OfflineSnapshotCache,
    base_dir: &Path,
    vol: &OfflineVolume,
) -> Result<Arc<OfflineSnapshot>, OfflineError> {
    if let Some((ts, snap)) = cache.lock().get(&vol.id)
        && *ts == vol.captured_at
    {
        return Ok(Arc::clone(snap));
    }
    let loaded = Arc::new(load_snapshot(base_dir, &vol.id)?);
    cache.lock().insert(
        vol.id.clone(),
        (loaded.volume.captured_at, Arc::clone(&loaded)),
    );
    Ok(loaded)
}

/// App-wide GPUI store wrapping [`CatalogData`] and [`OfflineManifest`].
pub(crate) struct CatalogStore {
    data: Arc<CatalogData>,
    offline: OfflineManifest,
    snapshot_cache: OfflineSnapshotCache,
    revision: u64,
    path: Option<PathBuf>,
    offline_dir: Option<PathBuf>,
    loaded: bool,
    edited: bool,
    writer: Option<flume::Sender<Arc<CatalogData>>>,
    save_task: Option<Task<()>>,
}

struct GlobalCatalog(Entity<CatalogStore>);

impl Global for GlobalCatalog {}

impl CatalogStore {
    /// Initializes the store and loads `catalog.json` + `offline/manifest.json` off the UI thread.
    /// Passing `None` keeps everything in memory (tests & benchmarks).
    pub(crate) fn init(
        path: Option<PathBuf>,
        offline_dir: Option<PathBuf>,
        cx: &mut App,
    ) -> Entity<Self> {
        let store = cx.new(|_| Self {
            data: Arc::new(CatalogData::default()),
            offline: OfflineManifest::default(),
            snapshot_cache: Arc::new(Mutex::new(HashMap::new())),
            revision: 0,
            path: path.clone(),
            offline_dir: offline_dir.clone(),
            loaded: path.is_none(),
            edited: false,
            writer: None,
            save_task: None,
        });
        cx.set_global(GlobalCatalog(store.clone()));

        if path.is_some() || offline_dir.is_some() {
            let (tx, rx) = flume::bounded::<(Option<CatalogData>, Option<OfflineManifest>)>(1);
            crate::explorer::spawn_thread("catalog-load", move || {
                let cat = path.as_deref().and_then(|p| match CatalogData::load(p) {
                    Ok(data) => Some(data),
                    Err(err) => {
                        log::warn!("catalog: could not read {}: {err}", p.display());
                        None
                    }
                });
                let off = offline_dir.as_deref().and_then(|d| match load_manifest(d) {
                    Ok(m) => Some(m),
                    Err(err) => {
                        log::warn!("offline manifest: could not read {}: {err}", d.display());
                        None
                    }
                });
                let _ = tx.send((cat, off));
            });
            let weak = store.downgrade();
            cx.spawn(async move |cx| {
                let Ok((cat, off)) = rx.recv_async().await else {
                    return;
                };
                cx.update(|cx| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |this, cx| {
                            if let Some(data) = cat
                                && !this.edited
                            {
                                this.data = Arc::new(data);
                                this.revision = this.revision.wrapping_add(1);
                            }
                            if let Some(manifest) = off {
                                this.offline = manifest;
                            }
                            this.loaded = true;
                            cx.notify();
                        });
                    }
                });
            })
            .detach();
        }
        store
    }

    /// Returns the global store if initialized (`None` in isolated unit tests that skip startup).
    pub(crate) fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalCatalog>().map(|g| g.0.clone())
    }

    /// Returns the global store, creating an in-memory one on demand in tests.
    pub(crate) fn global(cx: &mut App) -> Entity<Self> {
        if let Some(existing) = Self::try_global(cx) {
            return existing;
        }
        Self::init(None, None, cx)
    }

    /// Monotonically increasing counter bumped on every catalog mutation (used in `FilterKey`).
    pub(crate) const fn revision(&self) -> u64 {
        self.revision
    }

    /// Immutable `Arc` snapshot of the catalog (cheap to hand to background search/evaluation).
    pub(crate) fn snapshot(&self) -> Arc<CatalogData> {
        Arc::clone(&self.data)
    }

    /// Direct read reference to the catalog data.
    pub(crate) fn data(&self) -> &CatalogData {
        &self.data
    }

    /// Current offline volumes manifest.
    pub(crate) fn offline_volumes(&self) -> &[OfflineVolume] {
        &self.offline.volumes
    }

    /// Directory where offline `.snap.z` files live.
    pub(crate) fn offline_dir(&self) -> Option<&Path> {
        self.offline_dir.as_deref()
    }

    /// Shared in-memory cache of decompressed offline snapshots for background threads.
    pub(crate) fn offline_cache(&self) -> OfflineSnapshotCache {
        Arc::clone(&self.snapshot_cache)
    }

    /// Whether any item currently has tags or notes (O(1) fast path for file list rendering).
    pub(crate) fn has_any_metadata(&self) -> bool {
        self.data.has_any_metadata()
    }

    /// Zero-allocation badge summary for file list rendering.
    pub(crate) fn badge_summary(&self, path: &Path) -> Option<BadgeSummary> {
        self.data.badge_summary(path)
    }

    /// Defined manual collections & smart folders in display order.
    pub(crate) fn collections(&self) -> &[CollectionDef] {
        &self.data.collections
    }

    /// User note attached to `path`, if any.
    pub(crate) fn note_for(&self, path: &Path) -> Option<&str> {
        self.data.note_for(path)
    }

    /// Whether `path`'s attached note contains `needle` (case-insensitive).
    pub(crate) fn matches_note_filter(&self, path: &Path, needle: &str) -> bool {
        self.data.matches_note_filter(path, needle)
    }

    fn mutate<R>(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut CatalogData) -> (bool, R),
    ) -> R {
        let mut copy = (*self.data).clone();
        let (changed, result) = f(&mut copy);
        if changed {
            self.data = Arc::new(copy);
            self.revision = self.revision.wrapping_add(1);
            self.edited = true;
            self.schedule_save(cx);
            cx.notify();
        }
        result
    }

    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        if self.writer.is_none() {
            let (tx, rx) = flume::unbounded::<Arc<CatalogData>>();
            self.writer = Some(tx);
            crate::explorer::spawn_thread("catalog-save", move || {
                while let Ok(mut latest) = rx.recv() {
                    while let Ok(newer) = rx.try_recv() {
                        latest = newer;
                    }
                    if let Err(err) = latest.save_atomic(&path) {
                        log::warn!("catalog: could not save {}: {err}", path.display());
                    }
                }
            });
        }
        self.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let _ = this.update(cx, |this, _| {
                if let Some(tx) = &this.writer {
                    let _ = tx.send(Arc::clone(&this.data));
                }
            });
        }));
    }

    // ───────────────────────── Notes ─────────────────────────

    pub(crate) fn set_note(
        &mut self,
        path: &Path,
        note: Option<&str>,
        cx: &mut Context<Self>,
    ) -> bool {
        let changed = self.mutate(cx, |d| {
            let changed = d.set_note(path, note);
            (changed, changed)
        });
        if changed {
            self.mirror_ads(&[path.to_path_buf()], cx);
        }
        changed
    }

    /// Imports tags and note recovered from NTFS Alternate Data Streams into the catalog for
    /// `path` (creating any missing tag definitions automatically). Never triggers an ADS write
    /// back because the streams already match disk.
    pub(crate) fn import_from_ads(
        &mut self,
        path: &Path,
        streams: &arke_platform::ads::CatalogStreams,
        cx: &mut Context<Self>,
    ) -> bool {
        if streams.is_empty() {
            return false;
        }
        self.mutate(cx, |d| {
            let mut changed = false;
            for tag_name in &streams.tags {
                let id = d
                    .tags
                    .iter()
                    .find(|t| t.name.eq_ignore_ascii_case(tag_name))
                    .map(|t| t.id)
                    .or_else(|| d.create_tag(tag_name, TagColor::Blue).map(|t| t.id));
                if let Some(id) = id {
                    changed |= d.add_tag(path, id);
                }
            }
            if let Some(note) = streams.note.as_deref()
                && d.note_for(path).is_none()
            {
                changed |= d.set_note(path, Some(note));
            }
            (changed, changed)
        })
    }

    fn mirror_ads(&self, paths: &[PathBuf], cx: &App) {
        // Skip disk writes for in-memory test stores (`self.path.is_none()`).
        if self.path.is_none() {
            return;
        }
        let enabled = crate::settings::SettingsStore::try_global(cx)
            .is_some_and(|s| s.read(cx).settings.sync_catalog_ads);
        if !enabled {
            return;
        }
        for path in paths {
            let tags: Vec<String> = self
                .data
                .tags_for(path)
                .into_iter()
                .map(|t| t.name)
                .collect();
            let note = self.data.note_for(path).map(ToOwned::to_owned);
            crate::catalog_ads::sync_if_enabled(path.clone(), tags, note, true);
        }
    }

    // ───────────────────────── Collections ─────────────────────────

    pub(crate) fn create_manual_collection(
        &mut self,
        name: &str,
        color: TagColor,
        items: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Option<CollectionDef> {
        self.mutate(cx, |d| {
            let res = d.create_manual_collection(name, color, items);
            (res.is_some(), res)
        })
    }

    pub(crate) fn create_smart_collection(
        &mut self,
        name: &str,
        color: TagColor,
        query: &str,
        scope: SmartScope,
        cx: &mut Context<Self>,
    ) -> Option<CollectionDef> {
        self.mutate(cx, |d| {
            let res = d.create_smart_collection(name, color, query, scope);
            (res.is_some(), res)
        })
    }

    pub(crate) fn delete_collection(&mut self, id: CollectionId, cx: &mut Context<Self>) -> bool {
        self.mutate(cx, |d| {
            let changed = d.delete_collection(id);
            (changed, changed)
        })
    }

    pub(crate) fn add_to_collection(
        &mut self,
        id: CollectionId,
        paths: &[PathBuf],
        cx: &mut Context<Self>,
    ) -> usize {
        self.mutate(cx, |d| {
            let added = d.add_to_collection(id, paths);
            (added > 0, added)
        })
    }

    pub(crate) fn remove_from_collection(
        &mut self,
        id: CollectionId,
        paths: &[PathBuf],
        cx: &mut Context<Self>,
    ) -> usize {
        self.mutate(cx, |d| {
            let removed = d.remove_from_collection(id, paths);
            (removed > 0, removed)
        })
    }

    // ───────────────────────── Path Rename Follow ─────────────────────────

    pub(crate) fn remap_path(&mut self, from: &Path, to: &Path, cx: &mut Context<Self>) -> bool {
        self.mutate(cx, |d| {
            let changed = d.remap_path(from, to);
            (changed, changed)
        })
    }

    // ───────────────────────── Offline Volumes ─────────────────────────

    /// Updates the in-memory offline manifest after a background snapshot capture completes.
    pub(crate) fn record_offline_volume(&mut self, volume: OfflineVolume, cx: &mut Context<Self>) {
        self.snapshot_cache.lock().remove(&volume.id);
        if let Some(existing) = self.offline.volumes.iter_mut().find(|v| v.id == volume.id) {
            *existing = volume;
        } else {
            self.offline.volumes.push(volume);
        }
        self.offline.volumes.sort_by(|a, b| a.label.cmp(&b.label));
        cx.notify();
    }

    /// Removes an offline volume snapshot on disk and updates the in-memory manifest.
    pub(crate) fn remove_offline_volume(&mut self, id: VolumeId, cx: &mut Context<Self>) {
        self.snapshot_cache.lock().remove(&id);
        self.offline.volumes.retain(|v| v.id != id);
        if let Some(dir) = self.offline_dir.clone() {
            crate::explorer::spawn_thread("offline-delete", move || {
                if let Err(err) = delete_snapshot(&dir, &id) {
                    log::warn!("offline snapshot delete failed: {err}");
                }
            });
        }
        cx.notify();
    }
}
