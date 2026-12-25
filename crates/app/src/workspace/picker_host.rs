// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Fork satellite module for `Workspace`: Open / Save file picker session hooks and dedicated
//! picker dialog body layout.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::{AnyElement, App, Context, Window, div, prelude::*};

use super::Workspace;
use crate::theme;

impl Workspace {
    /// Active Open / Save picker session, if this window was opened for `arke_dialog.dll`.
    pub(crate) fn picker(&self) -> Option<&Rc<crate::file_picker::PickSession>> {
        self.picker.as_ref()
    }

    /// Whether this window is serving an external Open / Save dialog request.
    pub(crate) const fn is_picker(&self) -> bool {
        self.picker.is_some()
    }

    /// Whether tab actions (`Ctrl+T`, switching, reopening) are enabled in this window.
    pub(super) fn tabs_allowed(&self, cx: &App) -> bool {
        !self.is_picker()
            || cx
                .try_global::<crate::settings::GlobalSettings>()
                .is_some_and(|g| g.0.read(cx).settings.dialog_show_tabs)
    }

    /// Whether split-pane / dual-pane actions are enabled in this window.
    pub(super) fn split_allowed(&self, cx: &App) -> bool {
        !self.is_picker()
            || cx
                .try_global::<crate::settings::GlobalSettings>()
                .is_some_and(|g| g.0.read(cx).settings.dialog_full_toolbar)
    }

    /// Number of open tabs in this window.
    pub(crate) const fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// Local folder paths currently displayed across all tabs in this window.
    pub(crate) fn open_folder_paths(&self, cx: &App) -> Vec<PathBuf> {
        self.tabs
            .iter()
            .filter_map(|tab| tab.view().read(cx).display_path().map(Path::to_path_buf))
            .collect()
    }

    /// Attaches an Open / Save picker session to this window and configures every pane for it.
    pub(crate) fn set_picker(
        &mut self,
        session: Rc<crate::file_picker::PickSession>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let filter = session.picker_filter();
        let show_hidden = session.req.show_hidden;
        let title = session.window_title();
        self.picker = Some(session);
        self.window_title.clone_from(&title);
        window.set_window_title(&title);
        for tab in &self.tabs {
            for pane in &tab.panes {
                pane.view.update(cx, |e, cx| {
                    e.set_picker_mode(filter.clone(), show_hidden, cx);
                });
            }
        }
        if let Some(session) = self.picker.clone() {
            crate::file_picker::sync_name(self, &session, cx);
        }
        cx.notify();
    }

    /// Updates the picker file-type filter across all panes of this window.
    pub(crate) fn apply_picker_filter(
        &self,
        filter: crate::explorer::PickerFilter,
        cx: &mut Context<Self>,
    ) {
        for tab in &self.tabs {
            for pane in &tab.panes {
                pane.view
                    .update(cx, |e, cx| e.set_picker_filter(filter.clone(), cx));
            }
        }
    }

    /// Dedicated Dialog layout for Open / Save picker windows: full-width Dialog header on top,
    /// optional clean navigation sidebar + file list in the middle, and full-width Dialog footer
    /// at the bottom.
    pub(super) fn render_picker_body(
        &self,
        start_clock: crate::explorer::StartClock,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let show_sidebar = crate::settings::SettingsStore::global(cx)
            .read(cx)
            .settings
            .dialog_show_sidebar;
        let header = crate::file_picker::render_header(self, window, cx);
        let footer = crate::file_picker::render_bar(self, window, cx);
        self.hand_start_clock(start_clock, cx);
        let panes = self.render_panes(window, cx);
        let left = show_sidebar.then(|| {
            div()
                .id("sidebar-column")
                .debug_selector(|| "sidebar-column".to_owned())
                .w(theme::sidebar_full_width())
                .flex_none()
                .h_full()
                .relative()
                .flex()
                .flex_col()
                .child(self.sidebar.clone())
        });
        let middle = div()
            .relative()
            .flex()
            .flex_1()
            .min_h_0()
            .children(left)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .when(!show_sidebar, |d| d.pl(theme::paper_gap()))
                    .child(panes),
            );
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .children(header)
            .child(middle)
            .children(footer)
            .into_any_element()
    }
}
