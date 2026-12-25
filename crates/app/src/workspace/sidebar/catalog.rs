// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Sidebar sections for the user catalog: Collections & Smart Folders, Offline Drives,
//! Duplicate Finder, and Disk Usage Treemap. Official Tags live in Arke's native tagging UI.
//!
//! Styled identically to native sidebar sections (`sections.rs` / `tree.rs`): `section_label`
//! (14 px semibold, 16 px icon), no hover background on headings, hover-revealed chevron that
//! collapses/expands, `IconButtonSize::Compact` action buttons on the right, and standard
//! `h_row_side` / 16 px-icon rows below. Supports drag-and-drop directly onto manual collections.

use arke_catalog::store::{CollectionId, CollectionKind};
use gpui::{
    AnyElement, ClickEvent, Context, ElementId, InteractiveElement as _, MouseButton, SharedString,
    div, prelude::*, svg,
};
use rust_i18n::t;

use super::Sidebar;
use super::sections::{section_label, section_rule};
use crate::a11y::A11yExt as _;
use crate::assets::Icon;
use crate::catalog_store::CatalogStore;
use crate::components::{IconButton, IconButtonSize};
use crate::explorer::drop_policy::Target as DropTarget;
use crate::explorer::{Added, DropPlace, TakesDrops as _};
use crate::theme;
use crate::workspace::{TooltipBelowExt as _, Workspace};

/// Collapse state for the sidebar's catalog sections.
#[derive(Default)]
pub(super) struct CatalogSidebarState {
    pub(super) cols_collapsed: bool,
    pub(super) offline_collapsed: bool,
}

impl Sidebar {
    /// Renders the collapsible Collections, Offline Drives, and Tools sections below the standard
    /// sidebar sections (omitted in Open/Save picker windows).
    pub(super) fn render_catalog_sections(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(store) = CatalogStore::try_global(cx) else {
            return Vec::new();
        };
        let mut out: Vec<AnyElement> = Vec::new();
        self.push_collections_section(&mut out, &store, cx);
        if !store.read(cx).offline_volumes().is_empty() {
            self.push_offline_section(&mut out, &store, cx);
        }
        Self::push_tools_row(&mut out, cx);
        out
    }

    fn push_collections_section(
        &self,
        out: &mut Vec<AnyElement>,
        store: &gpui::Entity<CatalogStore>,
        cx: &mut Context<Self>,
    ) {
        out.push(section_rule("catalog-cols"));
        let smart_btn = IconButton::new(
            "sidebar-new-smart",
            Icon::Search,
            t!("catalog.new_smart_folder").into_owned(),
        )
        .size(IconButtonSize::Compact)
        .icon_color(theme::text_subtle())
        .into_div()
        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
            let _ = this.workspace.update(cx, |ws, cx| {
                ws.open_new_smart_folder_modal(window, cx);
            });
        }))
        .tooltip_below(t!("catalog.new_smart_folder"))
        .into_any_element();

        let new_col_btn = IconButton::new(
            "sidebar-new-col",
            Icon::Plus,
            t!("catalog.new_collection").into_owned(),
        )
        .size(IconButtonSize::Compact)
        .icon_color(theme::text_subtle())
        .into_div()
        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
            let _ = this.workspace.update(cx, |ws, cx| {
                ws.open_new_collection_modal(Vec::new(), window, cx);
            });
        }))
        .tooltip_below(t!("catalog.new_collection"))
        .into_any_element();

        out.push(self.catalog_section_header(
            "catalog-cols-header",
            Icon::Shelf,
            t!("catalog.collections").into_owned(),
            self.catalog_ui.cols_collapsed,
            vec![smart_btn, new_col_btn],
            |this, cx| {
                this.catalog_ui.cols_collapsed = !this.catalog_ui.cols_collapsed;
                cx.notify();
            },
            cx,
        ));
        if self.catalog_ui.cols_collapsed {
            return;
        }
        let rows: Vec<_> = store
            .read(cx)
            .collections()
            .iter()
            .map(|col| {
                let (icon, count, can_drop) = match &col.kind {
                    CollectionKind::Manual { items } => (Icon::Shelf, Some(items.len()), true),
                    CollectionKind::Smart { .. } => (Icon::Search, None, false),
                };
                (col.id, col.name.clone(), col.color, icon, count, can_drop)
            })
            .collect();
        for (col_id, col_name, color, icon, count, can_drop) in rows {
            let lead = svg()
                .path(icon.path())
                .size(theme::icon())
                .flex_none()
                .text_color(theme::tag_dot(color.key()))
                .into_any_element();
            out.push(catalog_item_row(
                ("sidebar-col", col_id.0),
                SharedString::from(format!("sidebar-col-grp-{}", col_id.0)),
                lead,
                col_name,
                count.filter(|c| *c > 0),
                can_drop.then(|| collection_drop_place(col_id, &self.workspace)),
                ("del-col", col_id.0),
                t!("catalog.delete_collection").into_owned(),
                cx.listener(move |this, _: &ClickEvent, window, cx| {
                    let _ = this.workspace.update(cx, |ws, cx| {
                        ws.open_catalog_collection(col_id, false, window, cx);
                    });
                }),
                cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    CatalogStore::global(cx).update(cx, |c, cx| {
                        c.delete_collection(col_id, cx);
                    });
                }),
            ));
        }
    }

    fn push_offline_section(
        &self,
        out: &mut Vec<AnyElement>,
        store: &gpui::Entity<CatalogStore>,
        cx: &mut Context<Self>,
    ) {
        out.push(section_rule("catalog-offline"));
        out.push(self.catalog_section_header(
            "catalog-offline-header",
            Icon::Drive,
            t!("offline.drives").into_owned(),
            self.catalog_ui.offline_collapsed,
            Vec::new(),
            |this, cx| {
                this.catalog_ui.offline_collapsed = !this.catalog_ui.offline_collapsed;
                cx.notify();
            },
            cx,
        ));
        if self.catalog_ui.offline_collapsed {
            return;
        }
        let rows: Vec<_> = store
            .read(cx)
            .offline_volumes()
            .iter()
            .map(|vol| (vol.id.clone(), vol.display_name()))
            .collect();
        for (ix, (vol_id, label)) in rows.into_iter().enumerate() {
            let del_id = vol_id.clone();
            let lead = crate::assets::tinted(Icon::Drive, theme::icon(), theme::text_muted());
            out.push(catalog_item_row(
                ("sidebar-offline", ix),
                SharedString::from(format!("sidebar-offline-grp-{ix}")),
                lead,
                label,
                None,
                None,
                ("del-off", ix),
                t!("offline.delete_snapshot").into_owned(),
                cx.listener(move |this, _: &ClickEvent, window, cx| {
                    let _ = this.workspace.update(cx, |ws, cx| {
                        ws.open_offline_drive(vol_id.clone(), false, window, cx);
                    });
                }),
                cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    CatalogStore::global(cx).update(cx, |c, cx| {
                        c.remove_offline_volume(del_id.clone(), cx);
                    });
                }),
            ));
        }
    }

    /// Compact single-row bar housing both Duplicate Finder and Disk Usage Treemap side-by-side
    /// so sidebar tools never shrink vertical tab room in short windows.
    fn push_tools_row(out: &mut Vec<AnyElement>, cx: &mut Context<Self>) {
        out.push(section_rule("catalog-dedup"));
        let dedup_label = t!("dedup.title").into_owned();
        let disk_label = t!("disk_usage.title").into_owned();
        out.push(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(theme::s_4())
                .h(theme::h_row_side())
                .child(
                    div()
                        .id("sidebar-dedup")
                        .debug_selector(|| "sidebar-dedup".to_owned())
                        .a11y_button(dedup_label.clone())
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .items_center()
                        .gap(theme::s_6())
                        .px(theme::s_6())
                        .rounded(theme::r_8())
                        .hover(|s| s.bg(theme::wash()))
                        .cursor_pointer()
                        .tooltip_below(dedup_label.clone())
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            let _ = this.workspace.update(cx, |ws, cx| {
                                let root = ws.current_dir(cx);
                                ws.open_dedup_page(root, false, window, cx);
                            });
                        }))
                        .child(
                            svg()
                                .path(Icon::Copy.path())
                                .size(theme::icon())
                                .flex_none()
                                .text_color(theme::text_muted()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(theme::fs_12())
                                .text_color(theme::text())
                                .truncate()
                                .child(dedup_label),
                        ),
                )
                .child(
                    div()
                        .id("sidebar-disk-usage")
                        .debug_selector(|| "sidebar-disk-usage".to_owned())
                        .a11y_button(disk_label.clone())
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .items_center()
                        .gap(theme::s_6())
                        .px(theme::s_6())
                        .rounded(theme::r_8())
                        .hover(|s| s.bg(theme::wash()))
                        .cursor_pointer()
                        .tooltip_below(disk_label.clone())
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            let _ = this.workspace.update(cx, |ws, cx| {
                                let root = ws.current_dir(cx);
                                ws.open_disk_usage_page(root, false, window, cx);
                            });
                        }))
                        .child(crate::assets::tinted(
                            Icon::Drive,
                            theme::icon(),
                            theme::text_muted(),
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(theme::fs_12())
                                .text_color(theme::text())
                                .truncate()
                                .child(disk_label),
                        ),
                )
                .into_any_element(),
        );
    }

    /// Native-style collapsible sidebar section heading matching `sections.rs::section_header`:
    /// 14 px semibold text + 16 px muted icon, no hover background wash, hover-revealed chevron
    /// (always visible while collapsed), right-aligned action buttons, and a11y open/close support.
    fn catalog_section_header(
        &self,
        id: &'static str,
        icon: Icon,
        title: String,
        collapsed: bool,
        buttons: Vec<AnyElement>,
        toggle: fn(&mut Self, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let _ = self;
        let glyph = svg()
            .path(Icon::ChevronRight.path())
            .size(theme::icon_sm())
            .text_color(theme::text_subtle())
            .with_transformation(gpui::Transformation::rotate(gpui::percentage(
                if collapsed { 0. } else { 0.25 },
            )));
        div()
            .id(id)
            .debug_selector(move || id.to_owned())
            .a11y_button(title.clone())
            .a11y_open_close(!collapsed, cx.entity().downgrade(), move |this, _, cx| {
                toggle(this, cx);
            })
            .group(id)
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .rounded(theme::r_8())
            .cursor_pointer()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .child(section_label(id, icon, title))
                    .child(
                        div()
                            .h(theme::h_row_side())
                            .ml(-theme::s_4())
                            .flex()
                            .flex_none()
                            .items_center()
                            .when(!collapsed, |d| {
                                d.invisible().group_hover(id, gpui::Styled::visible)
                            })
                            .child(glyph),
                    ),
            )
            .when(!buttons.is_empty(), |d| {
                d.child(
                    div()
                        .flex()
                        .flex_none()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .children(buttons),
                )
            })
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                toggle(this, cx);
            }))
            .into_any_element()
    }
}

/// Shared row layout for sidebar Tags, Collections, and Offline Drives (icon + truncated label +
/// optional count + hover-revealed delete button + optional drag-and-drop target).
#[expect(clippy::too_many_arguments, reason = "shared sidebar row builder")]
fn catalog_item_row(
    id: impl Into<ElementId>,
    grp: SharedString,
    lead: AnyElement,
    label: String,
    count: Option<usize>,
    drop: Option<DropPlace>,
    del_id: impl Into<ElementId>,
    del_tip: String,
    on_open: impl Fn(&ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    on_delete: impl Fn(&ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .a11y_button(label.clone())
        .group(grp.clone())
        .flex_none()
        .flex()
        .items_center()
        .justify_between()
        .gap(theme::s_6())
        .h(theme::h_row_side())
        .px(theme::s_8())
        .rounded(theme::r_8())
        .hover(|s| s.bg(theme::wash()))
        .cursor_pointer()
        .on_click(on_open)
        .when_some(drop, gpui::Stateful::drop_target)
        .child(
            div()
                .flex()
                .items_center()
                .gap(theme::s_8())
                .min_w_0()
                .child(lead)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(theme::text())
                        .truncate()
                        .child(label),
                ),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(theme::s_4())
                .when_some(count, |d, c| {
                    d.child(
                        div()
                            .text_size(theme::fs_12())
                            .text_color(theme::text_subtle())
                            .child(c.to_string()),
                    )
                })
                .child(
                    div()
                        .invisible()
                        .group_hover(grp, gpui::Styled::visible)
                        .child(
                            IconButton::new(del_id, Icon::Close, del_tip)
                                .size(IconButtonSize::Small)
                                .icon_color(theme::text_subtle())
                                .on_click(on_delete),
                        ),
                ),
        )
        .into_any_element()
}

fn collection_drop_place(col_id: CollectionId, ws: &gpui::WeakEntity<Workspace>) -> DropPlace {
    DropPlace::new(DropTarget::Shelf, Workspace::tab_target(ws))
        .key(format!("catalog-col-{}", col_id.0))
        .on_add(move |added, _, cx| {
            if let Added::Shelf(items) = added {
                let paths: Vec<_> = items.into_iter().map(|(p, _)| p).collect();
                if !paths.is_empty() {
                    CatalogStore::global(cx).update(cx, |c, cx| {
                        c.add_to_collection(col_id, &paths, cx);
                    });
                }
            }
        })
}
