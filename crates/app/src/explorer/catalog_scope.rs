// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Fork satellite module for `Explorer` whole-PC search: offline drive snapshot hits and global
//! `tag:` / `note:` catalog queries.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use arke_core::index_query as iq;
use arke_core::{Entry, EntryKind, SearchHit, SearchResults};
use gpui::{App, Context};

use super::Explorer;
use super::scope::{MAX_COMPUTER_HITS, Scope};

/// Searches saved offline snapshots for volumes that are NOT currently plugged in (skipped when
/// the drive is present in `live_roots` so live NTFS hits aren't duplicated).
pub(super) fn search_offline_volumes(
    cache: &crate::catalog_store::OfflineSnapshotCache,
    offline_dir: &std::path::Path,
    volumes: &[arke_catalog::offline::OfflineVolume],
    live_roots: &HashSet<String>,
    parsed: &iq::Query,
    badge: &str,
) -> Vec<Arc<SearchHit>> {
    const PER_VOLUME_LIMIT: usize = 100;
    let mut hits = Vec::new();
    for vol in volumes {
        let norm_root = arke_catalog::store::normalize_path(&vol.root_hint);
        if live_roots.contains(&norm_root) {
            // Drive is currently connected; live NTFS index already covers it.
            continue;
        }
        let Ok(snap) = crate::catalog_store::load_offline_snapshot_cached(cache, offline_dir, vol)
        else {
            continue;
        };
        let root = vol.root_hint.as_path();
        let tag = Arc::<str>::from(format!("[{badge}] {}", vol.label));
        for entry in arke_catalog::offline::search_snapshot(&snap, parsed, PER_VOLUME_LIMIT) {
            let full = root.join(entry.rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
            let kind = if entry.is_dir {
                EntryKind::Dir
            } else {
                EntryKind::File
            };
            let modified = (entry.modified > 0).then(|| {
                std::time::UNIX_EPOCH
                    + std::time::Duration::from_secs(entry.modified.cast_unsigned())
            });
            hits.push(Arc::new(SearchHit {
                rel: Arc::from(full.to_string_lossy().as_ref()),
                entry: Entry::new(entry.name(), kind, entry.size, modified, 0),
                snippet: Some(Arc::clone(&tag)),
            }));
        }
    }
    hits
}

/// Starts a background search over saved offline drive snapshots when `query` is non-empty and at
/// least one snapshot exists. Returns `None` when there is nothing offline to search.
pub(super) fn spawn_offline_search(
    places: &[crate::shell::Place],
    query: &str,
    parsed: &iq::Query,
    cx: &App,
) -> Option<flume::Receiver<Vec<Arc<SearchHit>>>> {
    if query.is_empty() {
        return None;
    }
    let (cache, dir, vols) = crate::catalog_store::CatalogStore::try_global(cx).and_then(|s| {
        let s = s.read(cx);
        let dir = s.offline_dir()?.to_path_buf();
        let vols = s.offline_volumes().to_vec();
        let cache = s.offline_cache();
        (!vols.is_empty()).then_some((cache, dir, vols))
    })?;
    let badge = t!("offline.badge").into_owned();
    let live_roots: HashSet<String> = places
        .iter()
        .map(|p| arke_catalog::store::normalize_path(&p.path))
        .collect();
    let parsed = parsed.clone();
    let (tx, rx) = flume::bounded::<Vec<Arc<SearchHit>>>(1);
    super::spawn_thread("offline-search", move || {
        let hits = search_offline_volumes(&cache, &dir, &vols, &live_roots, &parsed, &badge);
        let _ = tx.send(hits);
    });
    Some(rx)
}

/// Appends `offline_hits` onto `results` (allocating only when offline hits are present).
pub(super) fn append_offline_hits(results: &mut SearchResults, offline_hits: Vec<Arc<SearchHit>>) {
    if offline_hits.is_empty() {
        return;
    }
    let mut combined = (*results.hits).clone();
    combined.extend(offline_hits);
    results.matched = u32::try_from(combined.len()).unwrap_or(u32::MAX);
    results.hits = Arc::new(combined);
}

/// Empty `SearchResults` placeholder when only offline snapshots (not the live PC index) ran.
pub(super) fn empty_search_results(generation: arke_core::service::Gen) -> SearchResults {
    SearchResults {
        generation,
        root: PathBuf::new(),
        matched: 0,
        hits: Arc::new(Vec::new()),
        scanned: 0,
        errors: 0,
        searching: false,
        truncated: false,
        contents: false,
        read: 0,
        similar: 0,
        missing: 0,
        unread: 0,
    }
}

impl Explorer {
    /// Evaluates a whole-PC query containing `tag:` or `note:` directly over `CatalogStore` on a
    /// background thread (works even when the NTFS drive index is disabled, and spans removable
    /// drives & network shares).
    pub(super) fn run_catalog_global(
        &mut self,
        serial: u64,
        parsed: iq::Query,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = crate::catalog_store::CatalogStore::try_global(cx) else {
            self.search.results = None;
            cx.notify();
            return;
        };
        let snapshot = store.read(cx).snapshot();
        let generation = self.search.service.current_gen();
        let (tx, rx) = flume::bounded::<SearchResults>(1);
        super::spawn_thread("catalog-search", move || {
            let note_needle = parsed.note_needle().unwrap_or("");
            let mut text_filter = arke_core::filter::QueryMatcher::from_query(&parsed);
            let mut hits: Vec<Arc<SearchHit>> = Vec::new();
            for meta in snapshot.items.values() {
                if !snapshot.matches_note_filter(&meta.path, note_needle) {
                    continue;
                }
                let (name, _) = arke_catalog::store::split_display_path(&meta.path);
                let path_str = meta.path.to_string_lossy();
                if !text_filter.is_empty() && !text_filter.matches(&name, &path_str) {
                    continue;
                }
                let fs_meta = std::fs::metadata(&meta.path).ok();
                let is_dir = fs_meta.as_ref().is_some_and(std::fs::Metadata::is_dir);
                let size = fs_meta
                    .as_ref()
                    .filter(|m| !m.is_dir())
                    .map_or(0, std::fs::Metadata::len);
                let modified_sys = fs_meta.as_ref().and_then(|m| m.modified().ok());
                let modified = fs_meta
                    .as_ref()
                    .map_or(0, arke_catalog::store::modified_unix);
                if !parsed.accepts(&name, is_dir, size, modified) {
                    continue;
                }
                let kind = if is_dir {
                    EntryKind::Dir
                } else {
                    EntryKind::File
                };
                hits.push(Arc::new(SearchHit {
                    rel: Arc::from(meta.path.to_string_lossy().as_ref()),
                    entry: Entry::new(name.as_str(), kind, size, modified_sys, 0),
                    snippet: meta.note.as_deref().map(Arc::from),
                }));
                if hits.len() >= MAX_COMPUTER_HITS {
                    break;
                }
            }
            let matched = u32::try_from(hits.len()).unwrap_or(u32::MAX);
            let scanned = snapshot.items.len() as u64;
            let _ = tx.send(SearchResults {
                generation,
                root: PathBuf::new(),
                hits: Arc::new(hits),
                matched,
                scanned,
                errors: 0,
                searching: false,
                truncated: false,
                contents: false,
                read: 0,
                similar: 0,
                missing: 0,
                unread: 0,
            });
        });
        self.pc_query.task = Some(cx.spawn(async move |this, cx| {
            let Ok(results) = rx.recv_async().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.pc_query.serial != serial {
                    return;
                }
                this.pc_query.task = None;
                if this.active_scope() != Scope::Computer {
                    return;
                }
                if this.show_search_results(results, super::search_select::Fresh::Query) {
                    cx.notify();
                }
            });
        }));
    }
}
