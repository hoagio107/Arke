// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Settings rows for Windows' Open / Save file dialog replacement (`arke_dialog.dll`).

use gpui::{AnyElement, ClickEvent, Context, Entity, Window, div, prelude::*};
use rust_i18n::t;

use super::rows::{card, icon_col, needs, set, sub_row_with, switch};
use super::{Page, SettingsPanel};
use crate::assets::Icon;
use crate::components::{Button, IconButton, IconButtonSize, field};
use crate::settings::SettingsStore;
use crate::text_input::{InputEvent, TextInput};
use crate::theme;

/// `row`, dimmed in a portable copy.
fn unless_portable(row: AnyElement) -> AnyElement {
    needs(!crate::paths::is_portable(), row)
}

/// "Use Arke for Open and Save dialogs": registers the per-user `arke_dialog.dll` proxy for
/// Windows' `IFileOpenDialog` / `IFileSaveDialog`.
pub(super) fn file_dialogs(p: &Page<'_>, _: &mut Context<SettingsPanel>) -> AnyElement {
    let available = crate::platform::dialog::dll_available();
    let desc = if available {
        t!("settings.dialogs_desc")
    } else {
        t!("settings.dialogs_missing_dll")
    };
    unless_portable(card(
        Icon::Open,
        t!("settings.dialogs"),
        Some(desc),
        switch("file-dialogs", p.s.replace_file_dialogs, |st| {
            st.replace_file_dialogs = !st.replace_file_dialogs;
        }),
    ))
}

/// Dialog UI toggle: navigation sidebar.
pub(super) fn dialog_show_sidebar(p: &Page<'_>, _: &mut Context<SettingsPanel>) -> AnyElement {
    unless_portable(sub_row_with(
        t!("settings.dialogs_show_sidebar"),
        Some(t!("settings.dialogs_show_sidebar_desc")),
        switch("dialog-show-sidebar", p.s.dialog_show_sidebar, |st| {
            st.dialog_show_sidebar = !st.dialog_show_sidebar;
        }),
    ))
}

/// Dialog UI toggle: horizontal folder tab strip.
pub(super) fn dialog_show_tabs(p: &Page<'_>, _: &mut Context<SettingsPanel>) -> AnyElement {
    unless_portable(sub_row_with(
        t!("settings.dialogs_show_tabs"),
        Some(t!("settings.dialogs_show_tabs_desc")),
        switch("dialog-show-tabs", p.s.dialog_show_tabs, |st| {
            st.dialog_show_tabs = !st.dialog_show_tabs;
        }),
    ))
}

/// Dialog UI toggle: full file-operations toolbar vs compact dialog toolbar.
pub(super) fn dialog_full_toolbar(p: &Page<'_>, _: &mut Context<SettingsPanel>) -> AnyElement {
    unless_portable(sub_row_with(
        t!("settings.dialogs_full_toolbar"),
        Some(t!("settings.dialogs_full_toolbar_desc")),
        switch("dialog-full-toolbar", p.s.dialog_full_toolbar, |st| {
            st.dialog_full_toolbar = !st.dialog_full_toolbar;
        }),
    ))
}

/// Dialog UI toggle: independent preview pane inside dialogs.
pub(super) fn dialog_preview_pane(p: &Page<'_>, _: &mut Context<SettingsPanel>) -> AnyElement {
    unless_portable(sub_row_with(
        t!("settings.dialogs_preview_pane"),
        Some(t!("settings.dialogs_preview_pane_desc")),
        switch("dialog-preview-pane", p.s.dialog_preview_pane, |st| {
            st.dialog_preview_pane = !st.dialog_preview_pane;
        }),
    ))
}

/// Probes `HKLM` once off the UI thread when Settings opens so the Admin toggle reflects reality.
pub(super) fn probe_machine_state(cx: &mut Context<SettingsPanel>) {
    if crate::paths::is_portable() {
        return;
    }
    let (tx, rx) = flume::bounded(1);
    crate::explorer::spawn_thread("dialog-hklm-check", move || {
        let _ = tx.send(crate::platform::dialog::is_machine_enabled());
    });
    cx.spawn(async move |this, cx| {
        if let Ok(on) = rx.recv_async().await {
            let _ = this.update(cx, |panel, cx| {
                if panel.dialog_machine_enabled != on {
                    panel.dialog_machine_enabled = on;
                    cx.notify();
                }
            });
        }
    })
    .detach();
}

/// Opt-in machine-wide (`HKLM`) dialog registration for Administrator apps (UAC).
pub(super) fn dialog_admin_apps(p: &Page<'_>, cx: &mut Context<SettingsPanel>) -> AnyElement {
    let enabled = p.panel.dialog_machine_enabled;
    let label = if enabled {
        t!("dialog_admin.disable")
    } else {
        t!("dialog_admin.enable")
    };
    let desc = if enabled {
        t!("dialog_admin.desc_on")
    } else {
        t!("dialog_admin.desc_off")
    };
    let btn = Button::new("dialog-admin-toggle", label.to_string())
        .in_row()
        .key_stop()
        .disabled(p.panel.dialog_machine_pending)
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            if this.dialog_machine_pending {
                return;
            }
            this.dialog_machine_pending = true;
            cx.notify();
            let target = !enabled;
            let (tx, rx) = flume::bounded(1);
            crate::explorer::spawn_thread("dialog-hklm-uac", move || {
                if let Err(err) = crate::platform::dialog::launch_elevated_machine_toggle(target) {
                    log::info!("dialog HKLM toggle did not complete: {err}");
                }
                let _ = tx.send(crate::platform::dialog::is_machine_enabled());
            });
            cx.spawn(async move |this, cx| {
                let now = rx.recv_async().await.ok();
                let _ = this.update(cx, |panel, cx| {
                    panel.dialog_machine_pending = false;
                    if let Some(now) = now {
                        panel.dialog_machine_enabled = now;
                    }
                    cx.notify();
                });
            })
            .detach();
        }));
    unless_portable(sub_row_with(
        t!("dialog_admin.title"),
        Some(desc),
        btn.into_any_element(),
    ))
}

/// Apps that keep Windows' own Open/Save file dialog instead of Arke.
pub(super) fn dialog_excluded_apps(p: &Page<'_>, cx: &mut Context<SettingsPanel>) -> AnyElement {
    let add_box = div()
        .flex()
        .items_center()
        .gap(theme::s_8())
        .child(field(&p.panel.dialog_app_input, p.window, cx).w(theme::scaled_px(180.)))
        .child(
            Button::new(
                "dialog-excluded-add",
                t!("settings.dialogs_excluded_add").to_string(),
            )
            .in_row()
            .key_stop()
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.add_dialog_excluded_app(window, cx);
            })),
        )
        .into_any_element();
    let header = sub_row_with(
        t!("settings.dialogs_excluded"),
        Some(t!("settings.dialogs_excluded_desc")),
        add_box,
    );
    let items = (!p.s.dialog_windows_apps.is_empty()).then(|| {
        let remove_label = t!("settings.dialogs_excluded_remove").into_owned();
        let pills = p.s.dialog_windows_apps.iter().enumerate().map(|(ix, app)| {
            let name = app.clone();
            let rm = app.clone();
            div()
                .h(theme::h_ctl_sm())
                .pl(theme::s_8())
                .pr(theme::s_4())
                .flex()
                .items_center()
                .gap(theme::s_4())
                .rounded(theme::r_4())
                .bg(theme::wash())
                .border_1()
                .border_color(theme::line())
                .text_size(theme::fs_12())
                .text_color(theme::text())
                .child(name)
                .child(
                    IconButton::new(
                        ("dialog-excluded-rm", ix),
                        Icon::Close,
                        remove_label.clone(),
                    )
                    .size(IconButtonSize::Small)
                    .quiet()
                    .danger(true)
                    .key_stop()
                    .on_click(move |_: &ClickEvent, _, cx| {
                        let target = rm.clone();
                        set(cx, |st| {
                            st.dialog_windows_apps
                                .retain(|a| !a.eq_ignore_ascii_case(&target));
                        });
                    }),
                )
        });
        div()
            .pl(theme::s_16() + icon_col() + theme::s_16())
            .pr(theme::s_16())
            .pb(theme::s_12())
            .flex()
            .flex_wrap()
            .gap(theme::s_6())
            .children(pills)
    });
    unless_portable(
        div()
            .flex()
            .flex_col()
            .child(header)
            .children(items)
            .into_any_element(),
    )
}

/// Normalizes a user-entered app name or path to a lowercase `.exe` file name.
fn normalize_dialog_app(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return None;
    }
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
    if base.is_empty() {
        return None;
    }
    let mut lower = base.to_ascii_lowercase();
    if !lower.contains('.') {
        lower.push_str(".exe");
    }
    Some(lower)
}

impl SettingsPanel {
    /// Adds the typed executable name to `Settings::dialog_windows_apps`.
    pub(super) fn add_dialog_excluded_app(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.dialog_app_input.read(cx).committed_text();
        if let Some(exe) = normalize_dialog_app(&raw) {
            self.dialog_app_input
                .update(cx, |input, cx| input.set_text("", cx));
            SettingsStore::global(cx).update(cx, |store, cx| {
                store.update(
                    |st| {
                        if !st
                            .dialog_windows_apps
                            .iter()
                            .any(|a| a.eq_ignore_ascii_case(&exe))
                        {
                            st.dialog_windows_apps.push(exe);
                            st.dialog_windows_apps.sort();
                        }
                    },
                    cx,
                );
            });
        }
        window.focus(&self.focus, cx);
    }

    pub(super) fn on_dialog_app_input(
        &mut self,
        _: &Entity<TextInput>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Changed => {}
            InputEvent::Confirm => self.add_dialog_excluded_app(window, cx),
            InputEvent::Cancel => window.focus(&self.focus, cx),
        }
    }
}
