// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! User file catalog, rich media inspection helpers, BLAKE3 duplicate file detection, and
//! offline drive snapshots.
//!
//! This crate holds pure domain logic and background-thread I/O with no GPUI or OS UI dependency,
//! so it compiles and tests identically on Windows and Linux.

#![cfg_attr(
    test,
    expect(
        clippy::unwrap_used,
        clippy::panic,
        reason = "a failing test should stop right there"
    )
)]

pub mod bulk_rename;
pub mod dedup;
pub mod inspect;
pub mod offline;
pub mod store;
