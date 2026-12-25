// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Fork satellite module for list/grid rows: subtle per-file note indicator badge (official
//! color tags are rendered by `explorer/view/tag_marks.rs`).

use arke_core::Entry;
use gpui::{AnyElement, App, div, prelude::*};

use crate::explorer::Explorer;
use crate::theme;

impl Explorer {
    /// Subtle note glyph for `entry` when it has a per-file catalog note, or `None` in the fast
    /// path when no metadata exists.
    pub(super) fn catalog_badges_for(&self, entry: &Entry, cx: &App) -> Option<AnyElement> {
        let dir = self.current_path()?;
        let store = crate::catalog_store::CatalogStore::try_global(cx)?;
        let cat = store.read(cx);
        if !cat.has_any_metadata() {
            return None;
        }
        let path = dir.join(&*entry.name);
        let summary = cat.badge_summary(&path)?;
        if !summary.has_note {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_none()
                .items_center()
                .child(
                    gpui::svg()
                        .path(crate::assets::Icon::PageLine.path())
                        .size(theme::icon_sm())
                        .flex_none()
                        .text_color(theme::text_subtle()),
                )
                .into_any_element(),
        )
    }
}
