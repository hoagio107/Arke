// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Lazy Details-view metadata columns: Date taken (EXIF), Duration, Bitrate/FPS (video & audio),
//! and Cloud sync status.
//!
//! Zero disk or shell I/O runs when none of these columns are visible. When shown in Details view,
//! only visible rows (plus a small read-ahead buffer) are probed off the UI thread, reusing
//! [`arke_core::photo_meta::load`] (shared with the photo wall & Dimensions column) for EXIF
//! capture dates and [`crate::shell::Shell::media_details`] (isolated thumbnail host) for media
//! duration and bitrate. `CloudStatus` reads already-scanned in-memory state with zero extra I/O.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use arke_core::Entry;
use arke_core::entry::CloudSync;
use arke_core::filetype::{FileKind, can_read_photo_header, kind_for_name};
use arke_core::media_info::{format_bitrate, format_duration, format_frame_rate};
use gpui::{Context, SharedString};
use rust_i18n::t;

use super::{AppEvent, Explorer, ViewMode, spawn_thread};
use crate::prefs::Col;
use crate::shell::Shell;

/// Rows below the viewport to probe ahead of scrolling.
const READ_AHEAD_ROWS: usize = 12;
/// Initial screen estimate before list height is measured.
const FIRST_SCREEN_ROWS: usize = 60;
/// Items probed between UI updates.
const BATCH: usize = 16;
/// Max cached entries per folder so huge directories stay bounded in RAM.
const MAX_KNOWN_META: usize = 4_096;

/// Background probe result for one row in the current folder.
pub(crate) struct MetaFound {
    pub(crate) name: Arc<str>,
    pub(crate) modified: Option<SystemTime>,
    pub(crate) bytes: u64,
    pub(crate) date_taken: Option<SharedString>,
    pub(crate) duration: Option<SharedString>,
    pub(crate) bitrate: Option<SharedString>,
}

#[derive(Clone, Debug)]
struct KnownMeta {
    modified: Option<SystemTime>,
    bytes: u64,
    probed_photo: bool,
    probed_media: bool,
    date_taken: SharedString,
    duration: SharedString,
    bitrate: SharedString,
}

impl KnownMeta {
    fn fits(&self, entry: &Entry) -> bool {
        self.modified == entry.modified && self.bytes == entry.size
    }

    fn covers(&self, entry: &Entry, need: ProbeNeed) -> bool {
        self.fits(entry) && (!need.photo || self.probed_photo) && (!need.media || self.probed_media)
    }
}

struct ProbeJob {
    token: u64,
    dir: PathBuf,
    batch: Vec<(Arc<str>, Option<SystemTime>, u64, ProbeNeed)>,
    cancel: Arc<AtomicBool>,
}

/// Per-folder cache of lazy extended metadata cells backed by a single reusable worker thread.
#[derive(Default)]
pub(super) struct MetaColumns {
    dir: Option<PathBuf>,
    token: u64,
    cancel: Arc<AtomicBool>,
    known: HashMap<Arc<str>, KnownMeta>,
    pending: HashSet<Arc<str>>,
    worker_tx: Option<flume::Sender<ProbeJob>>,
}

impl Drop for MetaColumns {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.worker_tx = None;
    }
}

impl MetaColumns {
    fn reset(&mut self, dir: PathBuf) {
        self.cancel.store(true, Ordering::Relaxed);
        self.cancel = Arc::default();
        self.dir = Some(dir);
        self.token += 1;
        self.known.clear();
        self.pending.clear();
    }

    fn stop(&mut self) {
        if !self.pending.is_empty() {
            self.cancel.store(true, Ordering::Relaxed);
            self.pending.clear();
        }
    }

    fn live_cancel(&mut self) -> Arc<AtomicBool> {
        if self.cancel.load(Ordering::Relaxed) {
            self.cancel = Arc::default();
        }
        Arc::clone(&self.cancel)
    }

    fn of(&self, entry: &Entry) -> Option<&KnownMeta> {
        self.known.get(&entry.name).filter(|k| k.fits(entry))
    }

    fn ensure_worker(
        &mut self,
        fs: &Arc<dyn arke_core::Fs>,
        shell: &Arc<dyn Shell>,
        events_tx: &flume::Sender<AppEvent>,
    ) -> flume::Sender<ProbeJob> {
        if let Some(tx) = &self.worker_tx
            && !tx.is_disconnected()
        {
            return tx.clone();
        }
        let (tx, rx) = flume::unbounded::<ProbeJob>();
        let fs = Arc::clone(fs);
        let shell = Arc::clone(shell);
        let events_tx = events_tx.clone();
        spawn_thread("meta-columns", move || {
            while let Ok(job) = rx.recv() {
                if job.cancel.load(Ordering::Relaxed) {
                    continue;
                }
                probe_batch(
                    &job.batch,
                    &job.dir,
                    fs.as_ref(),
                    shell.as_ref(),
                    &job.cancel,
                    |found| {
                        events_tx
                            .send(AppEvent::MetaColumns {
                                token: job.token,
                                found,
                            })
                            .is_ok()
                    },
                );
            }
        });
        self.worker_tx = Some(tx.clone());
        tx
    }
}

#[derive(Clone, Copy)]
struct ProbeNeed {
    photo: bool,
    media: bool,
}

fn entry_probe_need(entry: &Entry, want_photo: bool, want_media: bool) -> ProbeNeed {
    let photo = want_photo && can_read_photo_header(entry);
    let media = want_media
        && !entry.is_dir_like()
        && !entry.is_cloud_placeholder()
        && matches!(
            kind_for_name(&entry.name, entry.is_dir_like()),
            FileKind::Video | FileKind::Audio
        );
    ProbeNeed { photo, media }
}

impl Explorer {
    /// Formatted EXIF Date Taken cell (`YYYY-MM-DD`) when available.
    pub(super) fn date_taken_text(&self, entry: &Entry) -> SharedString {
        self.meta_columns
            .of(entry)
            .map_or_else(|| SharedString::from(""), |k| k.date_taken.clone())
    }

    /// Formatted audio/video Duration cell (`m:ss` / `h:mm:ss`) when available.
    pub(super) fn duration_text(&self, entry: &Entry) -> SharedString {
        self.meta_columns
            .of(entry)
            .map_or_else(|| SharedString::from(""), |k| k.duration.clone())
    }

    /// Human-readable cloud sync status for `entry`, derived purely from in-memory flags/states.
    pub(super) fn cloud_status_text(&self, entry: &Entry) -> SharedString {
        if let Some(sync) = self.cloud.snapshot().get(&entry.name).copied() {
            return match sync {
                CloudSync::Syncing => t!("col.cloud_syncing").into_owned().into(),
                CloudSync::NotSynced => t!("col.cloud_pending").into_owned().into(),
                CloudSync::OnlineOnly => t!("col.cloud_online").into_owned().into(),
            };
        }
        if entry.is_cloud_placeholder() {
            return t!("col.cloud_online").into_owned().into();
        }
        if entry.is_cloud_pinned() {
            return t!("col.cloud_pinned").into_owned().into();
        }
        if self.current_path().is_some_and(|dir| self.in_cloud(dir)) {
            return t!("col.cloud_local").into_owned().into();
        }
        SharedString::from("")
    }

    /// Before each render: lazily probes visible rows for any active metadata columns.
    pub(super) fn sync_meta_columns(&mut self, cx: &mut Context<Self>) {
        let details = self.view_mode == ViewMode::Details && !self.search.mode;
        let want_photo = details && self.col_shown(Col::DateTaken);
        let want_media = details && self.col_shown(Col::Duration);
        if !(want_photo || want_media) {
            self.meta_columns.stop();
            return;
        }
        let Some(model) = &self.model else { return };
        let dir = model.path.clone();
        if self.meta_columns.dir.as_deref() != Some(dir.as_path()) {
            self.meta_columns.reset(dir.clone());
        }
        if !self.media_ok(&dir, cx) {
            self.meta_columns.stop();
            return;
        }
        let Some(view) = self.view() else { return };
        let rows = self.rows_on_screen(&self.scroll);
        let rows = if rows.is_empty() {
            0..FIRST_SCREEN_ROWS
        } else {
            rows.start..rows.end + READ_AHEAD_ROWS
        };
        let items: Vec<usize> = rows.filter_map(|r| self.item_at_row(r)).collect();
        let mut batch: Vec<(Arc<str>, Option<SystemTime>, u64, ProbeNeed)> = Vec::new();
        for entry in items.into_iter().filter_map(|ix| view.get(ix)) {
            if self.meta_columns.pending.contains(&entry.name) {
                continue;
            }
            let need = entry_probe_need(entry, want_photo, want_media);
            if !(need.photo || need.media) {
                continue;
            }
            if self
                .meta_columns
                .known
                .get(&entry.name)
                .is_some_and(|k| k.covers(entry, need))
            {
                continue;
            }
            let existing = self.meta_columns.of(entry);
            let missing = ProbeNeed {
                photo: need.photo && !existing.is_some_and(|k| k.probed_photo),
                media: need.media && !existing.is_some_and(|k| k.probed_media),
            };
            if missing.photo || missing.media {
                self.meta_columns.pending.insert(Arc::clone(&entry.name));
                batch.push((Arc::clone(&entry.name), entry.modified, entry.size, missing));
            }
        }
        if batch.is_empty() {
            return;
        }
        let cancel = self.meta_columns.live_cancel();
        let token = self.meta_columns.token;
        let worker = self.meta_columns.ensure_worker(
            &self.services.fs,
            &self.services.shell,
            &self.events_tx,
        );
        let _ = worker.send(ProbeJob {
            token,
            dir,
            batch,
            cancel,
        });
    }

    /// Merges background metadata probe results into the current folder's column cache.
    pub(super) fn meta_columns_arrived(
        &mut self,
        token: u64,
        found: Vec<MetaFound>,
        cx: &mut Context<Self>,
    ) {
        if self.meta_columns.token != token {
            return;
        }
        for item in found {
            self.meta_columns.pending.remove(&item.name);
            let prev = self
                .meta_columns
                .known
                .get(&item.name)
                .filter(|p| p.modified == item.modified && p.bytes == item.bytes)
                .cloned();
            let probed_photo =
                item.date_taken.is_some() || prev.as_ref().is_some_and(|p| p.probed_photo);
            let probed_media = item.duration.is_some()
                || item.bitrate.is_some()
                || prev.as_ref().is_some_and(|p| p.probed_media);
            let date_taken = item
                .date_taken
                .or_else(|| prev.as_ref().map(|p| p.date_taken.clone()))
                .unwrap_or_default();
            let duration = item
                .duration
                .or_else(|| prev.as_ref().map(|p| p.duration.clone()))
                .unwrap_or_default();
            let bitrate = item
                .bitrate
                .or_else(|| prev.as_ref().map(|p| p.bitrate.clone()))
                .unwrap_or_default();
            if self.meta_columns.known.len() >= MAX_KNOWN_META
                && !self.meta_columns.known.contains_key(&item.name)
            {
                self.meta_columns.known.clear();
            }
            self.meta_columns.known.insert(
                item.name,
                KnownMeta {
                    modified: item.modified,
                    bytes: item.bytes,
                    probed_photo,
                    probed_media,
                    date_taken,
                    duration,
                    bitrate,
                },
            );
        }
        cx.notify();
    }
}

fn probe_batch(
    items: &[(Arc<str>, Option<SystemTime>, u64, ProbeNeed)],
    dir: &Path,
    fs: &dyn arke_core::Fs,
    shell: &dyn Shell,
    cancel: &AtomicBool,
    mut send: impl FnMut(Vec<MetaFound>) -> bool,
) {
    let cache = crate::media::thumb_cache();
    for chunk in items.chunks(BATCH) {
        let mut found = Vec::with_capacity(chunk.len());
        for (name, modified, bytes, need) in chunk {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let path = dir.join(&**name);
            let date_taken = need.photo.then(|| {
                let meta = arke_core::photo_meta::load(cache, fs, &path, *modified, *bytes);
                meta.taken.map_or_else(
                    || SharedString::from(""),
                    |d| SharedString::from(format!("{:04}-{:02}-{:02}", d.year, d.month, d.day)),
                )
            });
            let (duration, bitrate) = if need.media {
                let details = shell.media_details(&path).ok().flatten();
                let dur = details
                    .and_then(|d| d.duration_ms)
                    .map_or_default(format_duration);
                let rate = details.map_or_else(String::new, |d| {
                    let mut parts = Vec::new();
                    if let Some(bps) = d.bitrate {
                        parts.push(format_bitrate(bps));
                    }
                    if let Some(fps) = d.frame_rate {
                        parts.push(format_frame_rate(fps));
                    }
                    parts.join(" · ")
                });
                (
                    Some(SharedString::from(dur)),
                    Some(SharedString::from(rate)),
                )
            } else {
                (None, None)
            };
            found.push(MetaFound {
                name: Arc::clone(name),
                modified: *modified,
                bytes: *bytes,
                date_taken,
                duration,
                bitrate,
            });
        }
        if !send(found) {
            return;
        }
    }
}
