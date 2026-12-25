// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Fork satellite module for the unified Arke logo menu (`Edit layout…` + `Settings`).

use gpui::{AnyElement, App, ClickEvent, MouseButton, MouseDownEvent, WeakEntity, div, prelude::*};
use rust_i18n::t;

use super::sidebar::{SidebarAction, SidebarRow};
use super::{TooltipBelowExt as _, Workspace};
use crate::a11y::A11yExt as _;
use crate::theme;

impl Workspace {
    /// Unified app menu attached to the Arke logo: Edit layout and Settings.
    fn brand_menu_items() -> Vec<SidebarRow> {
        vec![
            (
                t!("layout.edit_menu").into_owned().into(),
                SidebarAction::Layout(super::arrange::LayoutAction::Edit),
            ),
            (
                t!("settings.title").into_owned().into(),
                SidebarAction::OpenSettings,
            ),
        ]
    }

    /// Clickable Arke logo that opens the unified menu (Edit layout & Settings), with an update
    /// dot whenever a new version is available. Middle-click or Ctrl+click opens Settings directly
    /// in a new tab.
    pub(super) fn brand_menu_trigger(
        id: &'static str,
        ws: WeakEntity<Self>,
        cx: &App,
    ) -> AnyElement {
        let tip = format!("{} · {}", t!("settings.title"), t!("layout.edit"));
        let ws_mid = ws.clone();
        let ws_right = ws.clone();
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .a11y(gpui::Role::Button, tip.clone())
            .relative()
            .flex_none()
            .size(theme::h_ctl())
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::r_8())
            .cursor_pointer()
            .hover(|s| s.bg(theme::wash_strong()))
            .active(|s| s.bg(theme::wash_strong()))
            .child(crate::brand::mark_icon())
            .children(super::rail::update_dot(cx))
            .tooltip_below(tip)
            .on_click(move |e: &ClickEvent, window, cx| {
                let pos = e.position();
                let mods = e.modifiers();
                let _ = ws.update(cx, |this, cx| {
                    if !this.ctrl_clicked_page(super::pages::PageKind::Settings, mods, window, cx) {
                        this.open_sidebar_menu(pos, Self::brand_menu_items(), cx);
                    }
                });
            })
            .on_mouse_down(
                MouseButton::Middle,
                move |e: &MouseDownEvent, window, cx| {
                    let ctrl = e.modifiers.control;
                    let _ = ws_mid.update(cx, |this, cx| {
                        this.open_page_in_background(
                            super::pages::PageKind::Settings,
                            ctrl,
                            window,
                            cx,
                        );
                    });
                },
            )
            .on_mouse_down(MouseButton::Right, move |e: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                let pos = e.position;
                let _ = ws_right.update(cx, |this, cx| {
                    this.open_sidebar_menu(pos, Self::brand_menu_items(), cx);
                });
            })
            .into_any_element()
    }
}
