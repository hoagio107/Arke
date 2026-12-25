// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Interactive Disk Usage Treemap page (`disk_usage_page.rs`).
//!
//! Powered directly by Arke's 3-tier folder counting stack:
//! 1. Live in-memory search index (`IndexService::usage_below`) — typically < 50 ms on indexed NTFS.
//! 2. Elevated `$MFT` file table reader (`SearchServiceJournal` + `dirsize::usage_from_listing`).
//! 3. Parallel cancellable directory walk (`dirsize::usage`) with throttled live progress.
//!
//! Combines subfolder totals with direct files in the active directory so both folders and large
//! standalone files appear together in a squarified treemap + ranked virtualized list.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use arke_core::dirsize::{self, Category, Space, Usage};
use arke_core::entry::EntryKind;
use arke_core::filetype::{FileKind, kind_for_path};
use arke_core::format::format_size;
use arke_core::path::shown_name;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable, KeyDownEvent, Render,
    Role, SharedString, Subscription, Task, UniformListScrollHandle, Window, div, prelude::*,
    relative, svg, uniform_list,
};
use rust_i18n::t;

use super::Workspace;
use super::disk_usage_layout::{TileKind, TreemapInput, TreemapRect, layout_treemap};
use crate::a11y::A11yExt as _;
use crate::assets::Icon;
use crate::components::{Button, ButtonSize, ButtonVariant, IconButton, IconButtonSize};
use crate::explorer::{Services, kind_icon, spawn_thread};
use crate::global_search::GlobalSearch;
use crate::keynav::KeyStop as _;
use crate::scrollbar::ScrollbarDrag;
use crate::theme;

/// Minimum interval between streaming UI updates while walking an unindexed directory.
const PROGRESS_EVERY: Duration = Duration::from_millis(120);

/// How the active directory's space was computed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CountSource {
    Index,
    FileTable,
    Walk,
}

/// One subfolder or direct file displayed in the treemap and ranked table.
#[derive(Clone, Debug)]
struct DiskItem {
    path: PathBuf,
    name: SharedString,
    bytes: u64,
    is_dir: bool,
    category: Category,
    kind: FileKind,
}

/// Message streamed from the background disk-usage scanner.
struct ScanUpdate {
    generation: u64,
    usage: Usage,
    items: Vec<DiskItem>,
    source: CountSource,
    done: bool,
}

/// Events emitted by [`DiskUsageView`] to [`Workspace`].
pub(super) enum DiskUsagePageEvent {
    /// Open `dir` in the Explorer pane and close the Disk Usage page.
    OpenFolder(PathBuf),
    /// Reveal `path` in its parent folder in the Explorer pane.
    Reveal(PathBuf),
    /// Launch the Duplicate Finder rooted at `dir`.
    FindDuplicates(PathBuf),
    /// Close the Disk Usage page.
    Close,
}

/// GPUI view for the interactive Disk Usage Treemap page.
pub(super) struct DiskUsageView {
    /// Root the user originally opened this page on (`Esc` steps up to here before closing).
    initial_root: PathBuf,
    /// Directory currently displayed.
    current_dir: PathBuf,
    services: Services,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    scrollbar_drag: ScrollbarDrag,
    generation: u64,
    cancel: Arc<AtomicBool>,
    scanning: bool,
    usage: Usage,
    items: Vec<DiskItem>,
    rects: Vec<TreemapRect>,
    source: Option<CountSource>,
    selected: Option<usize>,
    hovered: Option<usize>,
    scan_task: Option<Task<()>>,
}

impl gpui::EventEmitter<DiskUsagePageEvent> for DiskUsageView {}

impl Focusable for DiskUsageView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Drop for DiskUsageView {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl DiskUsageView {
    fn new(root: PathBuf, services: Services, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            initial_root: root.clone(),
            current_dir: root,
            services,
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            scrollbar_drag: ScrollbarDrag::default(),
            generation: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            scanning: false,
            usage: Usage::default(),
            items: Vec::new(),
            rects: Vec::new(),
            source: None,
            selected: None,
            hovered: None,
            scan_task: None,
        };
        this.start_scan(cx);
        this
    }

    /// Drills down or navigates to `dir` and kicks off a fresh scan.
    fn navigate_to(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if arke_core::path::same(&self.current_dir, &dir) {
            return;
        }
        self.current_dir = dir;
        self.selected = None;
        self.hovered = None;
        self.start_scan(cx);
    }

    fn go_up(&mut self, cx: &mut Context<Self>) {
        if let Some(parent) = arke_core::path::parent(&self.current_dir) {
            self.navigate_to(parent, cx);
        }
    }

    fn stop_scan(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        self.scanning = false;
        self.scan_task = None;
        cx.notify();
    }

    fn start_scan(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Arc::clone(&cancel);
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.scanning = true;
        self.usage = Usage::default();
        self.items.clear();
        self.rects.clear();
        self.selected = None;
        self.hovered = None;
        self.source = None;

        let dir = self.current_dir.clone();
        let fs = Arc::clone(&self.services.fs);
        let index = GlobalSearch::local_service(cx);
        let (tx, rx) = flume::bounded::<ScanUpdate>(4);

        spawn_thread("arke-disk-usage", move || {
            crate::platform::sys::lower_io_priority();
            run_disk_usage_scan(&fs, index.as_deref(), &dir, generation, &cancel, &tx);
        });

        self.scan_task = Some(cx.spawn(async move |this, cx| {
            while let Ok(update) = rx.recv_async().await {
                let is_done = update.done;
                let ok = this
                    .update(cx, |this, cx| {
                        if this.generation != update.generation {
                            return;
                        }
                        this.apply_update(update, cx);
                    })
                    .is_ok();
                if !ok || is_done {
                    break;
                }
            }
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation && this.scanning {
                    this.scanning = false;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn apply_update(&mut self, update: ScanUpdate, cx: &mut Context<Self>) {
        self.usage = update.usage;
        self.items = update.items;
        self.source = Some(update.source);
        self.scanning = !update.done;
        let inputs: Vec<TreemapInput> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.bytes > 0)
            .map(|(index, it)| TreemapInput {
                index,
                bytes: it.bytes,
            })
            .collect();
        self.rects = layout_treemap(&inputs);
        if self.selected.is_some_and(|i| i >= self.items.len()) {
            self.selected = None;
        }
        if self.hovered.is_some_and(|i| i >= self.items.len()) {
            self.hovered = None;
        }
        cx.notify();
    }

    fn activate_item(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(item) = self.items.get(ix).cloned() else {
            return;
        };
        if item.is_dir {
            self.navigate_to(item.path, cx);
        } else {
            cx.emit(DiskUsagePageEvent::Reveal(item.path));
        }
    }

    fn total_bytes(&self) -> u64 {
        let items_sum: u64 = self.items.iter().map(|it| it.bytes).sum();
        self.usage.bytes.max(items_sum)
    }

    fn source_label(&self) -> String {
        match self.source {
            Some(CountSource::Index) => t!("disk_usage.source_index").into_owned(),
            Some(CountSource::FileTable) => t!("disk_usage.source_mft").into_owned(),
            Some(CountSource::Walk) => t!("disk_usage.source_walk").into_owned(),
            None => String::new(),
        }
    }

    fn breadcrumbs(&self) -> Vec<(String, PathBuf)> {
        let mut chain = Vec::new();
        let mut cursor = Some(self.current_dir.clone());
        while let Some(path) = cursor {
            let label = shown_name(&path);
            let next = arke_core::path::parent(&path);
            chain.push((label, path));
            cursor = next;
        }
        chain.reverse();
        chain
    }

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let total = format_size(self.total_bytes());
        let subtitle = if self.scanning {
            t!(
                "disk_usage.scanning_summary",
                size = total,
                files = self.usage.files,
                folders = self.usage.folders
            )
            .into_owned()
        } else {
            let src = self.source_label();
            let base = t!(
                "disk_usage.summary",
                size = total,
                files = self.usage.files,
                folders = self.usage.folders
            )
            .into_owned();
            if src.is_empty() {
                base
            } else {
                format!("{base}  ·  {src}")
            }
        };

        let can_go_up = arke_core::path::parent(&self.current_dir).is_some();
        let open_dir = self.current_dir.clone();
        let dedup_dir = self.current_dir.clone();

        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap(theme::s_12())
            .px(theme::s_16())
            .py(theme::s_12())
            .border_b_1()
            .border_color(theme::line())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(theme::s_2())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::s_8())
                            .child(
                                svg()
                                    .path(Icon::Drive.path())
                                    .size(theme::icon())
                                    .text_color(theme::signal()),
                            )
                            .child(
                                div()
                                    .text_size(theme::fs_15())
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme::text())
                                    .child(t!("disk_usage.title").into_owned()),
                            ),
                    )
                    .child(
                        div()
                            .id("disk-usage-summary")
                            .a11y_live(Role::Status, subtitle.clone())
                            .text_size(theme::fs_12())
                            .text_color(theme::text_subtle())
                            .truncate()
                            .child(subtitle),
                    ),
            )
            .child(self.render_header_actions(can_go_up, open_dir, dedup_dir, cx))
            .into_any_element()
    }

    fn render_header_actions(
        &self,
        can_go_up: bool,
        open_dir: PathBuf,
        dedup_dir: PathBuf,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(theme::s_6())
            .child(
                Button::new("du-up", t!("disk_usage.up"))
                    .size(ButtonSize::Small)
                    .variant(ButtonVariant::Subtle)
                    .icon(Icon::ArrowUp)
                    .key_stop()
                    .disabled(!can_go_up)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.go_up(cx);
                    })),
            )
            .child(
                Button::new("du-open-explorer", t!("disk_usage.open_folder"))
                    .size(ButtonSize::Small)
                    .variant(ButtonVariant::Subtle)
                    .icon(Icon::Folder)
                    .key_stop()
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.emit(DiskUsagePageEvent::OpenFolder(open_dir.clone()));
                    })),
            )
            .child(
                Button::new("du-find-dups", t!("dedup.find_here"))
                    .size(ButtonSize::Small)
                    .variant(ButtonVariant::Subtle)
                    .icon(Icon::Copy)
                    .key_stop()
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.emit(DiskUsagePageEvent::FindDuplicates(dedup_dir.clone()));
                    })),
            )
            .child(if self.scanning {
                Button::new("du-stop", t!("dedup.stop"))
                    .size(ButtonSize::Small)
                    .variant(ButtonVariant::Subtle)
                    .icon(Icon::Close)
                    .key_stop()
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.stop_scan(cx);
                    }))
            } else {
                Button::new("du-rescan", t!("disk_usage.rescan"))
                    .size(ButtonSize::Small)
                    .variant(ButtonVariant::Primary)
                    .icon(Icon::Refresh)
                    .key_stop()
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.start_scan(cx);
                    }))
            })
            .child(
                IconButton::new("du-close", Icon::Close, t!("window.close"))
                    .size(IconButtonSize::Medium)
                    .key_stop()
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                        cx.emit(DiskUsagePageEvent::Close);
                    })),
            )
            .into_any_element()
    }

    fn render_breadcrumbs(&self, cx: &mut Context<Self>) -> AnyElement {
        let crumbs = self.breadcrumbs();
        let last = crumbs.len().saturating_sub(1);
        div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap(theme::s_4())
            .px(theme::s_16())
            .py(theme::s_6())
            .border_b_1()
            .border_color(theme::line())
            .children(
                crumbs
                    .into_iter()
                    .enumerate()
                    .flat_map(|(ix, (label, path))| {
                        let is_last = ix == last;
                        let mut els: Vec<AnyElement> = Vec::with_capacity(2);
                        if ix > 0 {
                            els.push(
                                svg()
                                    .path(Icon::ChevronRight.path())
                                    .size(theme::icon_sm())
                                    .text_color(theme::text_subtle())
                                    .into_any_element(),
                            );
                        }
                        els.push(
                            Button::new(("du-crumb", ix), label)
                                .size(ButtonSize::Small)
                                .variant(if is_last {
                                    ButtonVariant::Subtle
                                } else {
                                    ButtonVariant::Quiet
                                })
                                .key_stop()
                                .disabled(is_last)
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.navigate_to(path.clone(), cx);
                                }))
                                .into_any_element(),
                        );
                        els
                    }),
            )
            .into_any_element()
    }

    fn render_category_bar(&self) -> AnyElement {
        let total = self.usage.bytes;
        let cats: Vec<(Category, u64)> = Category::ALL
            .into_iter()
            .map(|c| (c, self.usage.categories[c.index()]))
            .filter(|&(_, b)| b > 0)
            .collect();

        div()
            .flex()
            .flex_none()
            .flex_col()
            .gap(theme::s_6())
            .px(theme::s_16())
            .py(theme::s_8())
            .border_b_1()
            .border_color(theme::line())
            .child(
                div()
                    .w_full()
                    .h(theme::scaled_px(8.))
                    .rounded(theme::r_4())
                    .overflow_hidden()
                    .bg(theme::card())
                    .flex()
                    .when(total > 0, |d| {
                        d.children(cats.iter().enumerate().map(|(ix, &(cat, bytes))| {
                            let frac = (bytes as f32) / (total as f32);
                            div()
                                .id(("du-cat-seg", ix))
                                .h_full()
                                .w(relative(frac))
                                .bg(category_color(cat))
                        }))
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(theme::s_12())
                    .children(cats.into_iter().map(|(cat, bytes)| {
                        let pct = share_percent(bytes, total);
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::s_4())
                            .text_size(theme::fs_11())
                            .text_color(theme::text_muted())
                            .child(
                                div()
                                    .size(theme::scaled_px(8.))
                                    .rounded(theme::r_4())
                                    .bg(category_color(cat)),
                            )
                            .child(format!(
                                "{} · {} ({:.1}%)",
                                category_name(cat),
                                format_size(bytes),
                                pct
                            ))
                    })),
            )
            .into_any_element()
    }

    fn render_treemap(&self, cx: &mut Context<Self>) -> AnyElement {
        let total = self.total_bytes();
        if self.rects.is_empty() {
            let msg = if self.scanning {
                t!("disk_usage.scanning").into_owned()
            } else {
                t!("disk_usage.empty").into_owned()
            };
            return div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(theme::s_8())
                .child(
                    svg()
                        .path(Icon::Drive.path())
                        .size(theme::icon_empty())
                        .text_color(theme::text_subtle()),
                )
                .child(
                    div()
                        .text_size(theme::fs_13())
                        .text_color(theme::text_subtle())
                        .child(msg),
                )
                .into_any_element();
        }

        let tiles = self
            .rects
            .iter()
            .enumerate()
            .map(|(tile_ix, rect)| self.render_tile(tile_ix, *rect, total, cx));

        div()
            .id("du-treemap-canvas")
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .m(theme::s_12())
            .rounded(theme::r_8())
            .bg(theme::frame())
            .children(tiles)
            .into_any_element()
    }

    fn render_tile(
        &self,
        tile_ix: usize,
        rect: TreemapRect,
        total: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pct = share_percent(rect.bytes, total);
        let size_str = format_size(rect.bytes);
        let show_title = rect.w >= 0.085 && rect.h >= 0.065;
        let show_meta = rect.w >= 0.11 && rect.h >= 0.11;

        let (label, accent, wash, item_ix, is_dir) = match rect.kind {
            TileKind::Item(ix) => {
                let item = &self.items[ix];
                let (accent, wash) = item_palette(item);
                (item.name.clone(), accent, wash, Some(ix), item.is_dir)
            }
            TileKind::OtherSmall { count } => (
                SharedString::from(t!("disk_usage.other_small", count = count).into_owned()),
                theme::text_subtle(),
                theme::catalog_wash("gray"),
                None,
                false,
            ),
        };

        let box_el = self.render_tile_box(
            tile_ix,
            TileSpec {
                label,
                accent,
                wash,
                item_ix,
                is_dir,
                show_title,
                show_meta,
                size_str,
                pct,
            },
            cx,
        );

        div()
            .absolute()
            .left(relative(rect.x))
            .top(relative(rect.y))
            .w(relative(rect.w))
            .h(relative(rect.h))
            .p(theme::s_2())
            .child(box_el)
            .into_any_element()
    }

    fn render_tile_box(
        &self,
        tile_ix: usize,
        spec: TileSpec,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_selected = spec.item_ix.is_some() && self.selected == spec.item_ix;
        let is_hovered = spec.item_ix.is_some() && self.hovered == spec.item_ix;
        let a11y_text = format!("{} — {} ({:.1}%)", spec.label, spec.size_str, spec.pct);
        let meta = format!("{} · {:.1}%", spec.size_str, spec.pct);

        let mut box_el = div()
            .id(("du-tile", tile_ix))
            .key_stop()
            .a11y_button(a11y_text)
            .size_full()
            .rounded(theme::r_4())
            .overflow_hidden()
            .bg(theme::card())
            .border_1()
            .border_color(if is_selected || is_hovered {
                theme::signal()
            } else {
                theme::line()
            })
            .flex()
            .cursor_pointer()
            .child(
                div()
                    .w(theme::scaled_px(3.))
                    .h_full()
                    .flex_none()
                    .bg(spec.accent),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .bg(spec.wash)
                    .px(theme::s_6())
                    .py(theme::s_4())
                    .flex()
                    .flex_col()
                    .justify_between()
                    .overflow_hidden()
                    .when(spec.show_title, |d| {
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(theme::s_4())
                                .min_w_0()
                                .when(spec.is_dir, |row| {
                                    row.child(
                                        svg()
                                            .path(Icon::Folder.path())
                                            .size(theme::icon_sm())
                                            .flex_none()
                                            .text_color(spec.accent),
                                    )
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(theme::fs_12())
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme::text())
                                        .child(spec.label),
                                ),
                        )
                    })
                    .when(spec.show_meta, |d| {
                        d.child(
                            div()
                                .truncate()
                                .text_size(theme::fs_11())
                                .text_color(theme::text_muted())
                                .child(meta),
                        )
                    }),
            );

        if let Some(ix) = spec.item_ix {
            box_el = box_el
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    if *hovered {
                        this.hovered = Some(ix);
                        cx.notify();
                    } else if this.hovered == Some(ix) {
                        this.hovered = None;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    this.selected = Some(ix);
                    if event.click_count() >= 2 {
                        this.activate_item(ix, cx);
                    } else {
                        cx.notify();
                    }
                }));
        }
        box_el.into_any_element()
    }

    fn render_ranked_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let count = self.items.len();
        let list = uniform_list(
            "du-ranked-list",
            count,
            cx.processor(|this, range: Range<usize>, _, cx| this.render_ranked_rows(range, cx)),
        )
        .track_scroll(&self.scroll)
        .px(theme::s_8())
        .py(theme::s_8())
        .flex_1();

        div()
            .w(theme::scaled_px(320.))
            .flex_none()
            .h_full()
            .border_l_1()
            .border_color(theme::line())
            .flex()
            .flex_col()
            .min_h_0()
            .child(
                div()
                    .flex_none()
                    .px(theme::s_12())
                    .py(theme::s_8())
                    .border_b_1()
                    .border_color(theme::line())
                    .text_size(theme::fs_12())
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::text_muted())
                    .child(t!("disk_usage.largest_items").into_owned()),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(list)
                    .child(crate::scrollbar::scrollbar(
                        self.scroll.0.borrow().base_handle.clone(),
                        Rc::clone(&self.scrollbar_drag),
                    )),
            )
            .into_any_element()
    }

    fn render_ranked_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let total = self.total_bytes();
        let biggest = self.items.first().map_or(1, |it| it.bytes.max(1));
        let row_h = theme::scaled_px(44.);
        range
            .filter_map(|ix| self.render_ranked_row(ix, total, biggest, row_h, cx))
            .collect()
    }

    fn render_ranked_row(
        &self,
        ix: usize,
        total: u64,
        biggest: u64,
        row_h: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let item = self.items.get(ix)?;
        let (accent, _) = item_palette(item);
        let is_selected = self.selected == Some(ix);
        let is_hovered = self.hovered == Some(ix);
        let pct = share_percent(item.bytes, total);
        let bar_frac = (item.bytes as f32) / (biggest as f32);
        let size_str = format_size(item.bytes);
        let a11y_label = format!("{} — {} ({:.1}%)", item.name, size_str, pct);

        Some(
            div()
                .id(("du-row", ix))
                .key_stop()
                .a11y_button(a11y_label)
                .h(row_h)
                .w_full()
                .px(theme::s_8())
                .rounded(theme::r_8())
                .bg(if is_selected {
                    theme::signal_tint()
                } else if is_hovered {
                    theme::wash()
                } else {
                    theme::paper()
                })
                .hover(|s| s.bg(theme::wash()))
                .cursor_pointer()
                .flex()
                .items_center()
                .gap(theme::s_8())
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    if *hovered {
                        this.hovered = Some(ix);
                        cx.notify();
                    } else if this.hovered == Some(ix) {
                        this.hovered = None;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    this.selected = Some(ix);
                    if event.click_count() >= 2 {
                        this.activate_item(ix, cx);
                    } else {
                        cx.notify();
                    }
                }))
                .child(div().flex_none().child(if item.is_dir {
                    svg()
                        .path(Icon::Folder.path())
                        .size(theme::icon())
                        .text_color(accent)
                        .into_any_element()
                } else {
                    kind_icon(item.kind, theme::icon()).into_any_element()
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(theme::s_2())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(theme::s_6())
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(theme::fs_12())
                                        .text_color(theme::text())
                                        .child(item.name.clone()),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(theme::fs_11())
                                        .text_color(theme::text_muted())
                                        .child(format!("{size_str} · {pct:.1}%")),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(theme::scaled_px(4.))
                                .rounded(theme::r_4())
                                .bg(theme::card())
                                .overflow_hidden()
                                .child(div().h_full().w(relative(bar_frac)).bg(accent)),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let total = self.total_bytes();
        let active_ix = self.hovered.or(self.selected);
        let detail = active_ix.and_then(|ix| self.items.get(ix)).map_or_else(
            || t!("disk_usage.hint").into_owned(),
            |item| {
                let pct = share_percent(item.bytes, total);
                format!(
                    "{}  ·  {} ({:.1}%)",
                    item.path.display(),
                    format_size(item.bytes),
                    pct
                )
            },
        );

        let selected_btn = self.selected.and_then(|ix| {
            let item = self.items.get(ix)?;
            let label = if item.is_dir {
                t!("disk_usage.drill_down")
            } else {
                t!("catalog.reveal")
            };
            Some(
                Button::new("du-footer-act", label)
                    .size(ButtonSize::Small)
                    .variant(ButtonVariant::Subtle)
                    .icon(Icon::Folder)
                    .key_stop()
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.activate_item(ix, cx);
                    })),
            )
        });

        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap(theme::s_12())
            .px(theme::s_16())
            .py(theme::s_8())
            .border_t_1()
            .border_color(theme::line())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(theme::fs_12())
                    .text_color(theme::text_muted())
                    .child(detail),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(theme::s_8())
                    .when(self.usage.partial, |d| {
                        d.child(
                            div()
                                .text_size(theme::fs_11())
                                .text_color(theme::tag_dot("amber"))
                                .child(t!("disk_usage.partial").into_owned()),
                        )
                    })
                    .children(selected_btn),
            )
            .into_any_element()
    }
}

impl Render for DiskUsageView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("disk-usage-page")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
                if e.keystroke.key == "escape" {
                    cx.stop_propagation();
                    if arke_core::path::same(&this.current_dir, &this.initial_root) {
                        cx.emit(DiskUsagePageEvent::Close);
                    } else {
                        this.go_up(cx);
                    }
                } else if e.keystroke.key == "enter"
                    && let Some(ix) = this.selected
                {
                    cx.stop_propagation();
                    this.activate_item(ix, cx);
                }
            }))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::paper())
            .child(self.render_header(cx))
            .child(self.render_breadcrumbs(cx))
            .child(self.render_category_bar())
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .flex()
                    .child(self.render_treemap(cx))
                    .child(self.render_ranked_list(cx)),
            )
            .child(self.render_footer(cx))
    }
}

/// Runs the 3-tier folder count (`IndexService::usage_below` → `$MFT` → `dirsize::usage`) and
/// combines subfolder sizes with direct files in `dir`. Background thread only.
fn run_disk_usage_scan(
    fs: &Arc<dyn arke_core::Fs>,
    index: Option<&arke_core::index_service::IndexSet>,
    dir: &Path,
    generation: u64,
    cancel: &AtomicBool,
    tx: &flume::Sender<ScanUpdate>,
) {
    let direct_files = read_direct_files(fs.as_ref(), dir, cancel);
    if cancel.load(Ordering::Relaxed) {
        return;
    }

    let profiles = if cfg!(test) {
        None
    } else {
        crate::platform::sys::search_service_profiles()
    };

    let mut last_sent: Option<Instant> = None;
    let send = |space: &Space, source: CountSource, done: bool, last: &mut Option<Instant>| {
        if !done && last.is_some_and(|t| t.elapsed() < PROGRESS_EVERY) {
            return;
        }
        *last = Some(Instant::now());
        let items = build_items(space, &direct_files);
        let _ = tx.send(ScanUpdate {
            generation,
            usage: space.usage,
            items,
            source,
            done,
        });
    };

    // Tier 1: live in-memory search index (< 50 ms on indexed NTFS drives).
    if let Some(ix) = index
        && let Some(space) = ix.usage_below(dir, 0, profiles.as_ref(), cancel, &mut |so_far| {
            send(so_far, CountSource::Index, false, &mut last_sent);
        })
    {
        send(&space, CountSource::Index, true, &mut last_sent);
        return;
    }
    if cancel.load(Ordering::Relaxed) {
        return;
    }

    // Tier 2: elevated $MFT table listing when the search service is installed and dir is a drive
    // root or on a spinning disk.
    if !cfg!(test)
        && crate::platform::sys::search_service_installed()
        && let Some(root) = drive_root(dir)
        && (arke_core::path::same(dir, &root) || crate::platform::sys::drive_seeks(&root))
    {
        let journal = crate::platform::sys::SearchServiceJournal::new();
        if let Ok(space) =
            dirsize::usage_from_listing(&journal, fs.as_ref(), dir, 0, profiles.as_ref(), cancel)
        {
            send(&space, CountSource::FileTable, true, &mut last_sent);
            return;
        }
        if cancel.load(Ordering::Relaxed) {
            return;
        }
    }

    // Tier 3: parallel directory walk with throttled streaming progress.
    if let Some(space) = dirsize::usage(fs.as_ref(), dir, 0, cancel, &mut |so_far| {
        send(so_far, CountSource::Walk, false, &mut last_sent);
    }) {
        send(&space, CountSource::Walk, true, &mut last_sent);
    }
}

fn drive_root(path: &Path) -> Option<PathBuf> {
    let root: PathBuf = path.components().take(2).collect();
    (root.components().count() == 2 && root.to_string_lossy().ends_with('\\')).then_some(root)
}

fn read_direct_files(fs: &dyn arke_core::Fs, dir: &Path, cancel: &AtomicBool) -> Vec<DiskItem> {
    let Ok(iter) = fs.read_dir(dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for item in iter {
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let Ok(entry) = item else { continue };
        if !matches!(entry.kind, EntryKind::File) {
            continue;
        }
        let path = dir.join(&*entry.name);
        let ext = path
            .extension()
            .map_or_default(|e| e.to_string_lossy().to_ascii_lowercase());
        let category = Category::of_extension(&ext);
        let kind = kind_for_path(&path, false);
        files.push(DiskItem {
            path,
            name: SharedString::from(entry.name.as_ref().to_owned()),
            bytes: entry.size,
            is_dir: false,
            category,
            kind,
        });
    }
    files
}

fn build_items(space: &Space, direct_files: &[DiskItem]) -> Vec<DiskItem> {
    let mut items = Vec::with_capacity(space.children.len() + direct_files.len());
    for (path, bytes) in &space.children {
        items.push(DiskItem {
            name: SharedString::from(shown_name(path)),
            path: path.clone(),
            bytes: *bytes,
            is_dir: true,
            category: Category::Other,
            kind: FileKind::Folder,
        });
    }
    items.extend(direct_files.iter().cloned());
    items.sort_by(|a, b| {
        b.bytes.cmp(&a.bytes).then_with(|| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        })
    });
    items
}

fn share_percent(bytes: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (bytes as f64) * 100.0 / (total as f64)
    }
}

fn category_color(category: Category) -> gpui::Rgba {
    let kind = match category {
        Category::Code => FileKind::Code,
        Category::Video => FileKind::Video,
        Category::Images => FileKind::Image,
        Category::Documents => FileKind::Document,
        Category::Audio => FileKind::Audio,
        Category::Archives => FileKind::Archive,
        Category::Other => return theme::text_subtle(),
    };
    theme::kind_color(kind)
}

fn category_name(category: Category) -> String {
    match category {
        Category::Code => t!("props.cat_code"),
        Category::Video => t!("props.cat_video"),
        Category::Images => t!("props.cat_images"),
        Category::Documents => t!("props.cat_documents"),
        Category::Audio => t!("props.cat_audio"),
        Category::Archives => t!("props.cat_archives"),
        Category::Other => t!("props.cat_other"),
    }
    .into_owned()
}

fn item_palette(item: &DiskItem) -> (gpui::Rgba, gpui::Rgba) {
    if item.is_dir {
        return (theme::tag_dot("amber"), theme::catalog_wash("amber"));
    }
    let wash_key = match item.category {
        Category::Code => "blue",
        Category::Video => "purple",
        Category::Images => "teal",
        Category::Documents => "green",
        Category::Audio => "orange",
        Category::Archives => "red",
        Category::Other => "gray",
    };
    (category_color(item.category), theme::catalog_wash(wash_key))
}

/// Styling and label bundle passed from [`DiskUsageView::render_tile`] to
/// [`DiskUsageView::render_tile_box`].
struct TileSpec {
    label: SharedString,
    accent: gpui::Rgba,
    wash: gpui::Rgba,
    item_ix: Option<usize>,
    is_dir: bool,
    show_title: bool,
    show_meta: bool,
    size_str: String,
    pct: f64,
}

/// Active Disk Usage Treemap page held by [`super::pages::Pages`].
pub(super) struct DiskUsagePage {
    pub(super) view: Entity<DiskUsageView>,
    pub(super) owner: super::pages::Owner,
    _events: Subscription,
}

impl Workspace {
    pub(super) fn disk_usage_open(&self) -> bool {
        self.pages
            .disk_usage
            .as_ref()
            .is_some_and(|p| self.shows(&p.owner))
    }

    pub(super) fn disk_usage_focus(&self, cx: &App) -> Option<FocusHandle> {
        self.pages
            .disk_usage
            .as_ref()
            .map(|p| p.view.focus_handle(cx))
    }

    /// Opens the interactive Disk Usage Treemap page rooted at `root`.
    pub(super) fn open_disk_usage_page(
        &mut self,
        root: PathBuf,
        new_tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if new_tab {
            self.open_page_tab(window, cx);
        } else {
            self.clear_pages_here();
        }
        let services = self.services.clone();
        let view = cx.new(|cx| DiskUsageView::new(root, services, cx));
        let events = cx.subscribe_in(&view, window, Self::on_disk_usage_page_event);
        let focus = view.focus_handle(cx);
        self.pages.disk_usage = Some(DiskUsagePage {
            view,
            owner: self.owner_here(new_tab, cx),
            _events: events,
        });
        window.focus(&focus, cx);
        cx.notify();
    }

    fn on_disk_usage_page_event(
        &mut self,
        _: &Entity<DiskUsageView>,
        event: &DiskUsagePageEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            DiskUsagePageEvent::OpenFolder(dir) => {
                self.pages.disk_usage = None;
                let view = self.active_view().clone();
                view.update(cx, |e, cx| {
                    e.navigate(dir.clone(), arke_core::NavKind::New, cx);
                });
                self.focus_active(window, cx);
                cx.notify();
            }
            DiskUsagePageEvent::Reveal(path) => {
                self.pages.disk_usage = None;
                if let Some(parent) = path.parent() {
                    let select: Option<Arc<str>> = path
                        .file_name()
                        .map(|n| Arc::from(n.to_string_lossy().as_ref()));
                    let view = self.active_view().clone();
                    view.update(cx, |e, cx| {
                        e.navigate_selecting(
                            parent.to_path_buf(),
                            arke_core::NavKind::New,
                            select,
                            cx,
                        );
                    });
                }
                self.focus_active(window, cx);
                cx.notify();
            }
            DiskUsagePageEvent::FindDuplicates(dir) => {
                self.open_dedup_page(dir.clone(), false, window, cx);
            }
            DiskUsagePageEvent::Close => {
                if let Some(page) = self.pages.disk_usage.take() {
                    self.dismiss_page(&page.owner, window, cx);
                }
            }
        }
    }

    /// Renders the Disk Usage Treemap page if owned by the active tab.
    pub(super) fn render_disk_usage_page(&self) -> Option<AnyElement> {
        let page = self
            .pages
            .disk_usage
            .as_ref()
            .filter(|p| self.shows(&p.owner))?;
        Some(page.view.clone().into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arke_core::entry::Entry;
    use arke_core::fake::FakeFs;

    #[test]
    fn scan_merges_subfolders_and_direct_files_sorted_descending() {
        let fs = FakeFs::new();
        let root = PathBuf::from(if cfg!(windows) { r"C:\Root" } else { "/root" });
        fs.insert_dir(
            root.clone(),
            vec![
                Entry::new("Docs", EntryKind::Dir, 0, None, 0),
                Entry::new("huge.mp4", EntryKind::File, 5_000, None, 0),
                Entry::new("small.txt", EntryKind::File, 100, None, 0),
            ],
        );
        fs.insert_dir(
            root.join("Docs"),
            vec![Entry::new("a.pdf", EntryKind::File, 2_000, None, 0)],
        );
        let cancel = AtomicBool::new(false);
        let (tx, rx) = flume::bounded(8);
        let fs_dyn: Arc<dyn arke_core::Fs> = fs;
        run_disk_usage_scan(&fs_dyn, None, &root, 1, &cancel, &tx);
        drop(tx);

        let last = rx
            .into_iter()
            .last()
            .expect("scan must emit a final update");
        assert!(last.done);
        assert_eq!(last.source, CountSource::Walk);
        assert_eq!(last.items.len(), 3);
        assert_eq!(last.items[0].name.as_ref(), "huge.mp4");
        assert_eq!(last.items[0].bytes, 5_000);
        assert_eq!(last.items[1].name.as_ref(), "Docs");
        assert_eq!(last.items[1].bytes, 2_000);
        assert!(last.items[1].is_dir);
        assert_eq!(last.items[2].name.as_ref(), "small.txt");
        assert_eq!(last.items[2].bytes, 100);
    }
}
