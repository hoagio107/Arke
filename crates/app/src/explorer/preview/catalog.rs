// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Fork satellite module for the preview pane: dominant color palette swatches, cross-folder
//! tags/notes rows, and Photoshop (`PSD`/`PSB`) header metadata loading.

use std::path::Path;

use arke_core::Fs;
use gpui::{AnyElement, ClickEvent, Context, Pixels, SharedString, div, prelude::*};
use rust_i18n::t;

use super::{
    IMAGE_SIDE, PageTurn, PluginPreview, Preview, PreviewBody, PreviewData, PreviewEvent,
    PreviewPane,
};
use crate::a11y::A11yExt as _;
use crate::theme;

/// Appends PSD/PSB dimensions (when not already shown) and color-mode summary to preview details.
pub(super) fn push_design_details(
    rows: &mut Vec<(String, String)>,
    design: Option<&arke_core::design::PsdInfo>,
    pixel_size_shown: bool,
) {
    let Some(psd) = design else {
        return;
    };
    if !pixel_size_shown {
        rows.push((
            t!("preview.dimensions").to_string(),
            format!("{} × {}", psd.width, psd.height),
        ));
    }
    rows.push((t!("inspect.color_mode").to_string(), psd.summary()));
}

/// Appends metadata rows returned by an installed preview plugin.
pub(super) fn push_plugin_details(
    rows: &mut Vec<(String, String)>,
    plugin: Option<&PluginPreview>,
) {
    let Some(plugin) = plugin else {
        return;
    };
    for (k, v) in &plugin.meta {
        rows.push((k.clone(), v.clone()));
    }
    if plugin.pages > 1 {
        rows.push((
            t!("preview.pages").to_string(),
            arke_core::format::format_count(plugin.pages as usize),
        ));
    }
    rows.push((
        t!("preview_plugins.previewed_by").to_string(),
        plugin.plugin_name.clone(),
    ));
}

/// Converts a plugin worker render into [`PreviewData::Image`] with dominant color swatches.
pub(super) fn plugin_data(render: super::plugins::PluginRender) -> PreviewData {
    let (width, height) = (render.image.width, render.image.height);
    let palette = arke_catalog::inspect::extract_palette(&render.image.rgba, width, height, 5);
    crate::media::to_render_image(render.image).map_or(PreviewData::Nothing, |image| {
        PreviewData::Image {
            image,
            width,
            height,
            info: None,
            palette,
            design: None,
            plugin: Some(PluginPreview {
                plugin_id: render.plugin_id,
                plugin_name: render.plugin_name,
                page: render.page,
                pages: render.pages,
                meta: render.meta,
                pending_page: None,
                page_serial: 0,
            }),
        }
    })
}

/// Wraps a decoded thumbnail with its dominant color palette and optional PSD header metadata.
pub(super) fn picture_data_with_design(
    picture: arke_core::thumbs::Thumbnail,
    design: Option<arke_core::design::PsdInfo>,
) -> PreviewData {
    let (width, height) = (picture.width, picture.height);
    let palette = arke_catalog::inspect::extract_palette(&picture.rgba, width, height, 5);
    crate::media::to_render_image(picture).map_or(PreviewData::Nothing, |image| {
        PreviewData::Image {
            image,
            width,
            height,
            info: None,
            palette,
            design,
            plugin: None,
        }
    })
}

/// Loads a design file's embedded thumbnail together with its PSD canvas/color-mode metadata.
pub(super) fn load_design(
    fs: &dyn Fs,
    path: &Path,
    design: arke_core::filetype::DesignFile,
) -> PreviewData {
    let psd = matches!(design, arke_core::filetype::DesignFile::Photoshop)
        .then(|| {
            fs.open(path)
                .ok()
                .and_then(|mut r| arke_core::design::psd_info(&mut r))
        })
        .flatten();
    arke_core::thumbs::design_thumbnail(fs, path, design, IMAGE_SIDE)
        .map_or(PreviewData::Nothing, |pic| {
            picture_data_with_design(pic, psd)
        })
}

impl PreviewPane {
    /// Floating prev / page / next overlay inside the side preview pane for multi-page plugin
    /// renders (e.g. multi-artboard `.ai` or multi-page `.cdr` files).
    pub(super) fn pane_plugin_pager(
        preview: &Preview,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let PreviewBody::Image {
            plugin: Some(plugin),
            ..
        } = &preview.body
        else {
            return None;
        };
        if plugin.pages < 2 {
            return None;
        }
        let page = plugin.pending_page.unwrap_or(plugin.page);
        let pages = plugin.pages;
        let label = t!(
            "preview.page_of",
            page = arke_core::format::format_count(page as usize + 1),
            pages = arke_core::format::format_count(pages as usize)
        )
        .into_owned();
        Some(
            div()
                .absolute()
                .bottom(theme::s_8())
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .id("pane-plugin-pager")
                        .flex()
                        .items_center()
                        .gap(theme::s_4())
                        .px(theme::s_6())
                        .py(theme::s_2())
                        .rounded(theme::R_FULL)
                        .bg(theme::overlay())
                        .border_1()
                        .border_color(theme::line_strong())
                        .shadow(theme::elev_float())
                        .text_size(theme::fs_11())
                        .text_color(theme::text())
                        .child(
                            crate::components::IconButton::new(
                                "pane-plugin-prev",
                                crate::assets::Icon::ArrowLeft,
                                t!("preview.prev_page"),
                            )
                            .size(crate::components::IconButtonSize::Small)
                            .quiet()
                            .key_stop()
                            .disabled(page == 0)
                            .on_click(cx.listener(
                                |this, _: &ClickEvent, _, cx| {
                                    this.turn_plugin_page(PageTurn::Prev, cx);
                                },
                            )),
                        )
                        .child(div().px(theme::s_4()).child(label))
                        .child(
                            crate::components::IconButton::new(
                                "pane-plugin-next",
                                crate::assets::Icon::ArrowRight,
                                t!("preview.next_page"),
                            )
                            .size(crate::components::IconButtonSize::Small)
                            .quiet()
                            .key_stop()
                            .disabled(page + 1 >= pages)
                            .on_click(cx.listener(
                                |this, _: &ClickEvent, _, cx| {
                                    this.turn_plugin_page(PageTurn::Next, cx);
                                },
                            )),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Dominant color swatches extracted from image previews; clicking a swatch copies its `#RRGGBB`
    /// hex code to the clipboard.
    pub(super) fn palette_row(
        preview: &Preview,
        label_w: Pixels,
        subtle: gpui::Rgba,
    ) -> Option<AnyElement> {
        let PreviewBody::Image { palette, .. } = &preview.body else {
            return None;
        };
        if palette.is_empty() {
            return None;
        }
        let swatches = palette.iter().copied().enumerate().map(|(ix, rgb)| {
            let hex = arke_catalog::inspect::format_hex(rgb);
            let copy_hex = hex.clone();
            div()
                .id(("pane-swatch", ix))
                .a11y_button(hex.clone())
                .size(theme::s_16())
                .rounded(theme::r_4())
                .bg(theme::rgb_swatch(rgb))
                .border_1()
                .border_color(theme::line_strong())
                .cursor_pointer()
                .hover(|s| s.border_color(theme::text()))
                .on_click(move |_: &ClickEvent, _, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_hex.clone()));
                })
                .tooltip(crate::workspace::tooltip(hex))
        });
        Some(
            div()
                .id("pane-palette-row")
                .flex()
                .items_center()
                .gap(theme::s_12())
                .child(
                    div()
                        .w(label_w)
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(theme::s_6())
                        .text_color(subtle)
                        .child(
                            gpui::svg()
                                .path(crate::assets::Icon::Accent.path())
                                .size(crate::theme::scaled_px(14.))
                                .flex_none()
                                .text_color(subtle),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(t!("inspect.colors").into_owned()),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(theme::s_6())
                        .children(swatches),
                )
                .into_any_element(),
        )
    }

    /// Per-file note row shown at the bottom of the side preview's details column (official Tags
    /// are rendered by `PreviewPane::preview_details`).
    pub(super) fn catalog_inspector_rows(
        preview: &Preview,
        label_w: Pixels,
        subtle: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap(theme::s_6())
            .pt(theme::s_4())
            .child(Self::catalog_note_row(preview, label_w, subtle, cx))
            .into_any_element()
    }

    fn catalog_note_row(
        preview: &Preview,
        label_w: Pixels,
        subtle: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let note: Option<String> = crate::catalog_store::CatalogStore::try_global(cx)
            .and_then(|s| s.read(cx).note_for(&preview.path).map(str::to_owned));
        let path_for_note = preview.path.clone();
        div()
            .id("pane-note-row")
            .flex()
            .items_start()
            .gap(theme::s_12())
            .child(
                div()
                    .w(label_w)
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(theme::s_6())
                    .text_color(subtle)
                    .child(
                        gpui::svg()
                            .path(crate::assets::Icon::PageLine.path())
                            .size(crate::theme::scaled_px(14.))
                            .flex_none()
                            .text_color(subtle),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(t!("catalog.note").into_owned()),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(theme::s_4())
                    .when_some(note, |d, text| {
                        d.child(
                            div()
                                .text_color(theme::text_muted())
                                .child(SharedString::from(text)),
                        )
                    })
                    .child(
                        crate::components::Button::new("pane-edit-note", t!("catalog.edit_note"))
                            .variant(crate::components::ButtonVariant::Subtle)
                            .size(crate::components::ButtonSize::Small)
                            .icon(crate::assets::Icon::Rename)
                            .key_stop()
                            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                cx.emit(PreviewEvent::OpenNoteDialog(path_for_note.clone()));
                            })),
                    ),
            )
            .into_any_element()
    }
}
