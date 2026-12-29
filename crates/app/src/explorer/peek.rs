// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Quiet-lane hover read-ahead (`peek.rs`).
//!
//! When the pointer rests on a local on-disk subfolder row for 150 ms, a single shared low-priority
//! background worker (`lower_io_priority()` / Windows Efficiency Mode) pre-lists that folder and
//! stores the sorted snapshot in a small per-tab LRU cache. Navigating into that folder then
//! paints immediately on frame 0 while `DirService::navigate` attaches the OS watcher and confirms
//! freshness in the background.
//!
//! Strict safety invariants:
//! - Never touches network shares (UNC or mapped drives via `NetProbe`), remote servers, archives,
//!   symlinks/junctions, or cloud online-only placeholders.
//! - Caps cache capacity (`MAX_CACHED_DIRS = 8`), entry count (`MAX_PEEK_ENTRIES = 25_000`), and
//!   freshness (`PEEK_TTL = 15 s`), and invalidates on watcher events, refreshes, or file ops.
//! - Uses a single shared worker thread (never spawns unbounded threads on mouse motion) with
//!   latest-wins job coalescing and a generation guard bumped on leave / navigation / `Drop`.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use arke_core::entry::EntryKind;
use arke_core::net::NetProbe;
use arke_core::service::resort;
use arke_core::{Entry, Fs, SortSpec};
use gpui::{Context, Task};
use parking_lot::Mutex;

use super::Explorer;

/// Dwell delay before pre-listing a hovered folder, avoiding wasted I/O on quick pointer sweeps.
const HOVER_DWELL: Duration = Duration::from_millis(150);

/// Maximum number of pre-listed folders held per tab.
const MAX_CACHED_DIRS: usize = 8;

/// Maximum entries read for a single speculative pre-list (caps memory and background work).
const MAX_PEEK_ENTRIES: usize = 25_000;

/// Freshness lifetime of a cached speculative listing.
const PEEK_TTL: Duration = Duration::from_secs(15);

/// Check cancellation every N entries while enumerating.
const CANCEL_CHECK_STRIDE: usize = 256;

/// Listing parameters a cached snapshot must match to be reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PeekOptions {
    pub(super) sort: SortSpec,
    pub(super) show_hidden: bool,
    pub(super) hidden_rules: u32,
}

/// One warm pre-listed folder ready for immediate display on navigation.
#[derive(Clone, Debug)]
pub(super) struct PeekHit {
    pub(super) entries: Arc<Vec<Entry>>,
    pub(super) sort: SortSpec,
    pub(super) hidden_count: usize,
}

#[derive(Clone, Debug)]
struct CachedEntry {
    path: PathBuf,
    opts: PeekOptions,
    entries: Arc<Vec<Entry>>,
    hidden_count: usize,
    captured_at: Instant,
}

/// Bounded LRU cache of recently pre-listed local folders.
#[derive(Default)]
struct PeekCache {
    items: VecDeque<CachedEntry>,
}

impl PeekCache {
    fn get(&mut self, path: &Path, opts: PeekOptions, now: Instant) -> Option<PeekHit> {
        self.evict_expired(now);
        let pos = self
            .items
            .iter()
            .position(|it| arke_core::path::same(&it.path, path) && it.opts == opts)?;
        let item = self.items.remove(pos)?;
        Some(PeekHit {
            entries: item.entries,
            sort: item.opts.sort,
            hidden_count: item.hidden_count,
        })
    }

    fn contains_fresh(&mut self, path: &Path, opts: PeekOptions, now: Instant) -> bool {
        self.evict_expired(now);
        self.items
            .iter()
            .any(|it| arke_core::path::same(&it.path, path) && it.opts == opts)
    }

    fn insert(
        &mut self,
        path: PathBuf,
        opts: PeekOptions,
        entries: Arc<Vec<Entry>>,
        hidden_count: usize,
        now: Instant,
    ) {
        self.evict_expired(now);
        self.items
            .retain(|it| !arke_core::path::same(&it.path, &path));
        while self.items.len() >= MAX_CACHED_DIRS {
            if let Some(evicted) = self.items.pop_front() {
                super::let_go::drop_list(evicted.entries);
            }
        }
        self.items.push_back(CachedEntry {
            path,
            opts,
            entries,
            hidden_count,
            captured_at: now,
        });
    }

    fn clear(&mut self) {
        for item in self.items.drain(..) {
            super::let_go::drop_list(item.entries);
        }
    }

    fn invalidate_under(&mut self, dir: &Path) {
        let mut i = 0;
        while i < self.items.len() {
            let matches = arke_core::path::same(&self.items[i].path, dir)
                || arke_core::path::is_within(&self.items[i].path, dir);
            if matches {
                if let Some(removed) = self.items.remove(i) {
                    super::let_go::drop_list(removed.entries);
                }
            } else {
                i += 1;
            }
        }
    }

    fn evict_expired(&mut self, now: Instant) {
        while let Some(front) = self.items.front() {
            if now.saturating_duration_since(front.captured_at) > PEEK_TTL {
                if let Some(expired) = self.items.pop_front() {
                    super::let_go::drop_list(expired.entries);
                }
            } else {
                break;
            }
        }
    }
}

struct PeekJob {
    fs: Arc<dyn Fs>,
    net_probe: Option<Arc<dyn NetProbe>>,
    path: PathBuf,
    opts: PeekOptions,
    token: u64,
    latest: Arc<AtomicU64>,
    cache: Arc<Mutex<PeekCache>>,
}

static WORKER: OnceLock<flume::Sender<PeekJob>> = OnceLock::new();

/// Weak references to every live pane's `PeekCache` so `droppable::drop_all` can free all
/// speculative listings immediately when Foldy enters tray mode or the system is low on memory.
static CACHES: Mutex<Vec<Weak<Mutex<PeekCache>>>> = Mutex::new(Vec::new());

/// Drops every live pane's speculative hover-peek cache and prunes dropped panes.
pub(crate) fn drop_all_caches() {
    let mut reg = CACHES.lock();
    reg.retain(|weak| {
        if let Some(cache) = weak.upgrade() {
            cache.lock().clear();
            true
        } else {
            false
        }
    });
}

fn worker() -> &'static flume::Sender<PeekJob> {
    WORKER.get_or_init(|| {
        // Unbounded sender with immediate drain-to-latest ensures hover never blocks the UI thread
        // while keeping at most one active scan at a time.
        let (tx, rx) = flume::unbounded::<PeekJob>();
        super::spawn_thread("arke-hover-peek", move || {
            crate::platform::sys::lower_io_priority();
            while let Ok(mut job) = rx.recv() {
                // Coalesce rapid hover jobs: drop superseded requests and run only the newest.
                while let Ok(newer) = rx.try_recv() {
                    job = newer;
                }
                run_peek_job(&job);
            }
        });
        tx
    })
}

/// Whether `path` is strictly a local on-disk directory candidate (no servers, archives, or UNC).
pub(super) fn eligible_path(path: &Path) -> bool {
    !arke_core::site::off_disk(path)
        && !matches!(
            arke_core::path::network_hint(path),
            arke_core::path::NetworkHint::Network
        )
        && !arke_core::fs::old_listing()
}

/// Runs one speculative local directory listing on the quiet background lane.
fn run_peek_job(job: &PeekJob) {
    if job.latest.load(Ordering::Acquire) != job.token || !eligible_path(&job.path) {
        return;
    }
    if job
        .net_probe
        .as_ref()
        .is_some_and(|probe| probe.unc(&job.path).is_some())
    {
        return;
    }
    let Ok(iter) = job.fs.read_dir(&job.path) else {
        return;
    };
    let mut visible = Vec::new();
    let mut hidden_count = 0usize;
    let mut seen = 0usize;
    let mut has_desktop_ini = false;
    let mut has_target_lnk = false;

    for item in iter {
        if seen.is_multiple_of(CANCEL_CHECK_STRIDE)
            && job.latest.load(Ordering::Acquire) != job.token
        {
            return;
        }
        seen += 1;
        if seen > MAX_PEEK_ENTRIES {
            return;
        }
        let Ok(entry) = item else {
            continue;
        };
        if entry.name.eq_ignore_ascii_case("desktop.ini") {
            has_desktop_ini = true;
        } else if entry.name.eq_ignore_ascii_case("target.lnk") {
            has_target_lnk = true;
        }
        if entry.concealed(job.opts.show_hidden) {
            hidden_count += 1;
        } else {
            visible.push(entry);
        }
    }
    // Windows folder shortcuts (`desktop.ini` + `target.lnk`) redirect to another target via
    // `DirService::FolderShortcut`; never bypass that resolution.
    if has_desktop_ini && has_target_lnk {
        return;
    }
    if job.latest.load(Ordering::Acquire) != job.token {
        return;
    }
    let sorted = Arc::new(resort(&visible, job.opts.sort));
    if job.latest.load(Ordering::Acquire) != job.token {
        return;
    }
    job.cache.lock().insert(
        job.path.clone(),
        job.opts,
        sorted,
        hidden_count,
        Instant::now(),
    );
}

/// Per-pane hover read-ahead coordinator.
pub(super) struct HoverPeek {
    cache: Arc<Mutex<PeekCache>>,
    latest: Arc<AtomicU64>,
    dwell: Option<(PathBuf, Task<()>)>,
}

impl Default for HoverPeek {
    fn default() -> Self {
        let cache = Arc::new(Mutex::new(PeekCache::default()));
        {
            let mut reg = CACHES.lock();
            reg.retain(|w| w.strong_count() > 0);
            reg.push(Arc::downgrade(&cache));
        }
        Self {
            cache,
            latest: Arc::new(AtomicU64::new(0)),
            dwell: None,
        }
    }
}

impl Drop for HoverPeek {
    fn drop(&mut self) {
        self.latest.fetch_add(1, Ordering::AcqRel);
        self.dwell = None;
        self.cache.lock().clear();
    }
}

impl HoverPeek {
    /// Cancels any pending dwell timer and in-flight speculative listing.
    pub(super) fn cancel_pending(&mut self) {
        self.dwell = None;
        self.latest.fetch_add(1, Ordering::AcqRel);
    }

    /// Drops every cached speculative listing (e.g. on Refresh, settings change, or file ops).
    pub(super) fn invalidate_all(&mut self) {
        self.cancel_pending();
        self.cache.lock().clear();
    }

    /// Invalidates cached listings at or below `dir` (e.g. when a watcher `Delta` arrives).
    pub(super) fn invalidate_under(&mut self, dir: &Path) {
        self.cache.lock().invalidate_under(dir);
    }

    /// Consumes a fresh pre-listed snapshot matching `path` and `opts`, if one is cached.
    pub(super) fn take(&mut self, path: &Path, opts: PeekOptions) -> Option<PeekHit> {
        self.cancel_pending();
        if !eligible_path(path) {
            return None;
        }
        self.cache.lock().get(path, opts, Instant::now())
    }

    /// Schedules a speculative read-ahead for `path` after [`HOVER_DWELL`] unless already cached
    /// or already awaiting dwell for the same folder.
    fn schedule(
        &mut self,
        path: PathBuf,
        opts: PeekOptions,
        fs: Arc<dyn Fs>,
        net_probe: Option<Arc<dyn NetProbe>>,
        cx: &mut Context<Explorer>,
    ) {
        if !eligible_path(&path) {
            self.cancel_pending();
            return;
        }
        if self
            .dwell
            .as_ref()
            .is_some_and(|(pending, _)| arke_core::path::same(pending, &path))
        {
            return;
        }
        if self
            .cache
            .lock()
            .contains_fresh(&path, opts, Instant::now())
        {
            self.dwell = None;
            return;
        }
        let token = self.latest.fetch_add(1, Ordering::AcqRel) + 1;
        let latest = Arc::clone(&self.latest);
        let cache = Arc::clone(&self.cache);
        let target = path.clone();
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOVER_DWELL).await;
            let still_active = this
                .read_with(cx, |explorer, _| {
                    explorer.peek.latest.load(Ordering::Acquire) == token
                })
                .unwrap_or(false);
            if !still_active {
                return;
            }
            let _ = worker().send(PeekJob {
                fs,
                net_probe,
                path: target,
                opts,
                token,
                latest,
                cache,
            });
        });
        self.dwell = Some((path, task));
    }
}

impl Explorer {
    /// Current peek options matching this pane's sort and hidden-file rules.
    pub(super) fn peek_options(&self) -> PeekOptions {
        PeekOptions {
            sort: self.list_sort(),
            show_hidden: self.display.show_hidden,
            hidden_rules: arke_core::entry::hidden_rules_version(),
        }
    }

    /// Triggered when the pointer enters or leaves row `ix` in the file list.
    pub(super) fn on_row_hover_peek(&mut self, ix: usize, hovered: bool, cx: &mut Context<Self>) {
        if !hovered {
            self.peek.cancel_pending();
            return;
        }
        if self.search.mode
            || self.renaming.is_some()
            || self.marquee.is_some()
            || self.context_menu.open.is_some()
            || cx.has_active_drag()
        {
            return;
        }
        let Some(dir) = self.current_path() else {
            return;
        };
        if !eligible_path(dir) {
            return;
        }
        let Some(view) = self.view() else {
            return;
        };
        let Some(entry) = view.get(ix) else {
            return;
        };
        // Only plain local folders; never links, files, archives, or online-only cloud placeholders.
        if !matches!(entry.kind, EntryKind::Dir) || entry.is_cloud_placeholder() {
            self.peek.cancel_pending();
            return;
        }
        let target = dir.join(&*entry.name);
        let opts = self.peek_options();
        let fs = Arc::clone(&self.services.fs);
        let net_probe = self.services.shell.net_probe();
        self.peek.schedule(target, opts, fs, net_probe, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arke_core::SortColumn;
    use arke_core::fake::FakeFs;

    fn sample_opts() -> PeekOptions {
        PeekOptions {
            sort: SortSpec::by(SortColumn::Name, true, false),
            show_hidden: false,
            hidden_rules: 0,
        }
    }

    #[test]
    fn rejects_off_disk_and_unc_paths() {
        assert!(!eligible_path(Path::new(r"\\server\share\docs")));
        assert!(!eligible_path(Path::new("sftp://host/home")));
        assert!(!eligible_path(Path::new("https://dav.example/files")));
        assert!(eligible_path(Path::new(r"C:\Users\Admin\Documents")));
    }

    #[test]
    fn cache_hits_matching_options_and_respects_ttl() {
        let mut cache = PeekCache::default();
        let now = Instant::now();
        let opts = sample_opts();
        let path = PathBuf::from(r"C:\Projects");
        let entries = Arc::new(vec![Entry::new("a.txt", EntryKind::File, 12, None, 0)]);

        cache.insert(path.clone(), opts, entries, 1, now);
        assert!(cache.contains_fresh(&path, opts, now));

        // Mismatched show_hidden misses cleanly.
        let other_opts = PeekOptions {
            show_hidden: true,
            ..opts
        };
        assert!(cache.get(&path, other_opts, now).is_none());

        // Expired after TTL misses cleanly.
        let expired = now + PEEK_TTL + Duration::from_secs(1);
        assert!(cache.get(&path, opts, expired).is_none());

        // Fresh matching request consumes the cached entry.
        let entries2 = Arc::new(vec![Entry::new("b.txt", EntryKind::File, 5, None, 0)]);
        cache.insert(path.clone(), opts, entries2, 2, now);
        let hit = cache.get(&path, opts, now + Duration::from_secs(2));
        assert!(hit.is_some());
        let hit = hit.unwrap();
        assert_eq!(hit.entries.len(), 1);
        assert_eq!(hit.hidden_count, 2);
        // Second take misses because the entry was consumed.
        assert!(
            cache
                .get(&path, opts, now + Duration::from_secs(2))
                .is_none()
        );
    }

    #[test]
    fn cache_evicts_oldest_beyond_capacity() {
        let mut cache = PeekCache::default();
        let now = Instant::now();
        let opts = sample_opts();
        for i in 0..=MAX_CACHED_DIRS {
            cache.insert(
                PathBuf::from(format!(r"C:\Dir{i}")),
                opts,
                Arc::new(Vec::new()),
                0,
                now,
            );
        }
        assert_eq!(cache.items.len(), MAX_CACHED_DIRS);
        assert!(!cache.contains_fresh(Path::new(r"C:\Dir0"), opts, now));
        assert!(cache.contains_fresh(Path::new(&format!(r"C:\Dir{MAX_CACHED_DIRS}")), opts, now));
    }

    #[test]
    fn scan_worker_populates_cache_and_skips_folder_shortcuts() {
        let fs = FakeFs::new();
        fs.insert_dir(
            r"C:\Work",
            vec![
                Entry::new("b.txt", EntryKind::File, 10, None, 0),
                Entry::new("a.txt", EntryKind::File, 20, None, 0),
            ],
        );
        fs.insert_dir(
            r"C:\Shortcut",
            vec![
                Entry::new("desktop.ini", EntryKind::File, 10, None, 0),
                Entry::new("target.lnk", EntryKind::File, 10, None, 0),
            ],
        );

        let cache = Arc::new(Mutex::new(PeekCache::default()));
        let latest = Arc::new(AtomicU64::new(1));
        let opts = sample_opts();

        run_peek_job(&PeekJob {
            fs: Arc::clone(&fs) as Arc<dyn Fs>,
            net_probe: None,
            path: PathBuf::from(r"C:\Work"),
            opts,
            token: 1,
            latest: Arc::clone(&latest),
            cache: Arc::clone(&cache),
        });
        let hit = cache
            .lock()
            .get(Path::new(r"C:\Work"), opts, Instant::now())
            .expect("normal folder should be cached");
        assert_eq!(hit.entries.len(), 2);
        assert_eq!(&*hit.entries[0].name, "a.txt");
        assert_eq!(&*hit.entries[1].name, "b.txt");

        // Folder shortcuts (`desktop.ini` + `target.lnk`) must not be cached.
        run_peek_job(&PeekJob {
            fs: fs as Arc<dyn Fs>,
            net_probe: None,
            path: PathBuf::from(r"C:\Shortcut"),
            opts,
            token: 1,
            latest,
            cache: Arc::clone(&cache),
        });
        assert!(
            cache
                .lock()
                .get(Path::new(r"C:\Shortcut"), opts, Instant::now())
                .is_none()
        );
    }

    #[test]
    fn scan_worker_drops_stale_token() {
        let fs = FakeFs::new();
        fs.insert_dir(
            r"C:\Work",
            vec![Entry::new("a.txt", EntryKind::File, 10, None, 0)],
        );
        let cache = Arc::new(Mutex::new(PeekCache::default()));
        let latest = Arc::new(AtomicU64::new(2));
        let opts = sample_opts();

        run_peek_job(&PeekJob {
            fs: fs as Arc<dyn Fs>,
            net_probe: None,
            path: PathBuf::from(r"C:\Work"),
            opts,
            token: 1,
            latest,
            cache: Arc::clone(&cache),
        });
        assert!(
            cache
                .lock()
                .get(Path::new(r"C:\Work"), opts, Instant::now())
                .is_none()
        );
    }

    #[test]
    fn drop_all_caches_clears_registered_hover_peek_entries() {
        let mut peek = HoverPeek::default();
        let opts = sample_opts();
        let path = PathBuf::from(r"C:\Projects\Demo");
        peek.cache.lock().insert(
            path.clone(),
            opts,
            Arc::new(vec![Entry::new("a.txt", EntryKind::File, 1, None, 0)]),
            0,
            Instant::now(),
        );
        assert!(
            peek.cache
                .lock()
                .contains_fresh(&path, opts, Instant::now())
        );
        drop_all_caches();
        assert!(peek.take(&path, opts).is_none());
    }
}
