// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Background NTFS Alternate Data Stream mirroring (`:arke.tags`, `:arke.note`) for `CatalogStore`.
//!
//! Runs all NTFS stream I/O on a single bounded low-priority background thread so tagging or
//! editing notes never touches disk on the GPUI UI thread.

use std::path::PathBuf;
use std::sync::OnceLock;

use arke_platform::ads::{CatalogStreams, read_catalog_streams, write_catalog_streams};

/// Maximum queued stream sync jobs before coalescing/dropping excess updates.
const QUEUE_CAP: usize = 64;

struct AdsSyncJob {
    path: PathBuf,
    tags: Vec<String>,
    note: Option<String>,
}

static SYNC_TX: OnceLock<flume::Sender<AdsSyncJob>> = OnceLock::new();

fn worker() -> &'static flume::Sender<AdsSyncJob> {
    SYNC_TX.get_or_init(|| {
        let (tx, rx) = flume::bounded::<AdsSyncJob>(QUEUE_CAP);
        crate::explorer::spawn_thread("arke-catalog-ads", move || {
            crate::platform::sys::lower_io_priority();
            while let Ok(job) = rx.recv() {
                if let Err(err) = write_catalog_streams(&job.path, &job.tags, job.note.as_deref()) {
                    log::debug!(
                        "catalog ADS mirror skipped for {}: {err}",
                        job.path.display()
                    );
                }
            }
        });
        tx
    })
}

/// Schedules an asynchronous NTFS ADS mirror update for `path` when `enabled` is true and `path`
/// lives on a local disk. Never blocks the UI thread.
pub(crate) fn sync_if_enabled(
    path: PathBuf,
    tags: Vec<String>,
    note: Option<String>,
    enabled: bool,
) {
    if !enabled || arke_core::site::off_disk(&path) || arke_core::path::is_unc(&path) {
        return;
    }
    let _ = worker().try_send(AdsSyncJob { path, tags, note });
}

/// Reads any persisted `:arke.tags` / `:arke.note` streams from `path` on a background thread and
/// sends them over `tx` when present. Used to recover metadata if a file was moved or renamed
/// outside Arke.
pub(crate) fn probe_item_async(path: PathBuf, tx: flume::Sender<CatalogStreams>) {
    if arke_core::site::off_disk(&path) || arke_core::path::is_unc(&path) {
        return;
    }
    crate::explorer::spawn_thread("arke-ads-probe", move || {
        if let Ok(Some(streams)) = read_catalog_streams(&path) {
            let _ = tx.send(streams);
        }
    });
}
