// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Off-UI-thread disposal of large collections (`let_go`).
//!
//! Dropping a 50k–500k item listing, filter result, or search result vector directly on the GPUI
//! UI thread frees hundreds of thousands of heap allocations synchronously and can stall a frame
//! for 10–30 ms. This module maintains a single bounded background disposal thread so heavy values
//! are dropped off the UI thread without spawning unbounded OS threads.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use arke_core::Entry;

/// Minimum element count that warrants offloading `drop` to the background disposal thread.
pub(crate) const HEAVY_LEN: usize = 10_000;

/// Bounded capacity of the disposal queue. When full, the caller falls back to dropping inline so
/// memory never grows unbounded.
const QUEUE_CAP: usize = 32;

/// Single-threaded background garbage chute.
static CHUTE: OnceLock<flume::Sender<Box<dyn FnOnce() + Send>>> = OnceLock::new();

fn chute() -> &'static flume::Sender<Box<dyn FnOnce() + Send>> {
    CHUTE.get_or_init(|| {
        let (tx, rx) = flume::bounded::<Box<dyn FnOnce() + Send>>(QUEUE_CAP);
        crate::explorer::spawn_thread("arke-let-go", move || {
            crate::platform::sys::lower_io_priority();
            while let Ok(job) = rx.recv() {
                job();
            }
        });
        tx
    })
}

/// Moves `value` onto the background disposal thread so its destructor runs off the UI thread.
/// Falls back to an immediate drop if the bounded queue is full.
pub(crate) fn drop_later<T: Send + 'static>(value: T) {
    let job: Box<dyn FnOnce() + Send> = Box::new(move || drop(value));
    if let Err(err) = chute().try_send(job) {
        // Queue is saturated (or worker exited): drop inline rather than leaking or blocking.
        drop(err.into_inner());
    }
}

/// Drops a heavy shared [`Entry`] list on the background disposal thread when its length reaches
/// [`HEAVY_LEN`]. Waits briefly on the worker if the last rendered frame still holds a reference
/// so the worker — not the UI thread — performs the final deallocation.
pub(crate) fn drop_list(list: Arc<Vec<Entry>>) {
    if list.len() < HEAVY_LEN {
        return;
    }
    let job: Box<dyn FnOnce() + Send> = Box::new(move || {
        const POLL: Duration = Duration::from_millis(25);
        const MAX_POLLS: usize = 20;
        for _ in 0..MAX_POLLS {
            if Arc::strong_count(&list) == 1 {
                break;
            }
            std::thread::sleep(POLL);
        }
        drop(list);
    });
    if let Err(err) = chute().try_send(job) {
        drop(err.into_inner());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::ThreadId;

    struct TrackDrop {
        caller: ThreadId,
        dropped: Arc<AtomicBool>,
        off_thread: Arc<AtomicBool>,
    }

    impl Drop for TrackDrop {
        fn drop(&mut self) {
            if std::thread::current().id() != self.caller {
                self.off_thread.store(true, Ordering::Release);
            }
            self.dropped.store(true, Ordering::Release);
        }
    }

    #[test]
    fn drop_later_runs_destructor_on_background_thread() {
        let dropped = Arc::new(AtomicBool::new(false));
        let off_thread = Arc::new(AtomicBool::new(false));
        let guard = TrackDrop {
            caller: std::thread::current().id(),
            dropped: Arc::clone(&dropped),
            off_thread: Arc::clone(&off_thread),
        };

        drop_later(guard);

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !dropped.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(dropped.load(Ordering::Acquire), "value must be dropped");
        assert!(
            off_thread.load(Ordering::Acquire),
            "destructor must run on the background disposal thread"
        );
    }

    #[test]
    fn drop_list_handles_small_lists_inline() {
        let small = Arc::new(Vec::new());
        drop_list(small);
    }
}
