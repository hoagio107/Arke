// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! BLAKE3 Duplicate Finder tab page (`arke_catalog::dedup`).
//!
//! Runs the 3-stage content-identity scanner (size -> sampled BLAKE3 -> full-byte BLAKE3) on a
//! background thread with live progress and cancellation, enforces keeping at least one copy per
//! group, and sends selected duplicates safely to the Recycle Bin.

use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arke_catalog::dedup::{
    DedupConfig, DedupPhase, DedupProgress, DedupType, DupGroup, KeepRule, scan_duplicates,
    select_deletions,
};
use arke_catalog::store::split_display_path;
use arke_core::filetype::{FileKind, kind_for_path};
use arke_core::format::format_size;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable, KeyDownEvent, Render,
    SharedString, Subscription, Task, UniformListScrollHandle, Window, div, prelude::*, svg,
    uniform_list,
};
use rust_i18n::t;

use super::Workspace;
use crate::assets::Icon;
use crate::components::{Button, ButtonSize, ButtonVariant, Checkbox, IconButton, IconButtonSize};
use crate::explorer::{Services, kind_icon, spawn_thread};
use crate::redraw::Stores;
use crate::scrollbar::ScrollbarDrag;
use crate::theme;

/// Events emitted from [`DedupView`] to [`Workspace`].
pub(super) enum DedupPageEvent {
    /// Reveal `path` in its containing folder.
    Reveal(PathBuf),
    /// One or more duplicate files were recycled; reload affected explorer tabs.
    Recycled,
    /// Close the duplicate finder page.
    Close,
}

/// Flattened row rendered inside the virtualized [`uniform_list`] so thousands of duplicate groups
/// scroll smoothly at fixed height without collapsing or building thousands of DOM nodes.
enum DedupRow {
    GroupHeader {
        gix: usize,
        count: usize,
        size: u64,
        reclaim: u64,
    },
    File {
        gix: usize,
        fix: usize,
        path: PathBuf,
        name: SharedString,
        parent: SharedString,
        kind: FileKind,
    },
}

/// GPUI entity rendering the BLAKE3 Duplicate Finder page.
pub(super) struct DedupView {
    root: PathBuf,
    services: Services,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    scrollbar_drag: ScrollbarDrag,
    file_type: DedupType,
    progress: DedupProgress,
    scanning: bool,
    deleting: bool,
    cancel: Arc<AtomicBool>,
    groups: Vec<DupGroup>,
    rows: Vec<DedupRow>,
    selected: HashSet<PathBuf>,
    selected_bytes: u64,
    reclaimable_bytes: u64,
    notice: Option<String>,
    scan_task: Option<Task<()>>,
    delete_task: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl gpui::EventEmitter<DedupPageEvent> for DedupView {}

impl Focusable for DedupView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Drop for DedupView {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

fn dedup_type_label(kind: DedupType) -> std::borrow::Cow<'static, str> {
    match kind {
        DedupType::All => t!("dedup.type_all"),
        DedupType::Images => t!("dedup.type_images"),
        DedupType::Design => t!("dedup.type_design"),
        DedupType::Videos => t!("dedup.type_videos"),
        DedupType::Documents => t!("dedup.type_documents"),
        DedupType::Archives => t!("dedup.type_archives"),
    }
}

const fn dedup_type_icon(kind: DedupType) -> Icon {
    match kind {
        DedupType::All => Icon::ViewList,
        DedupType::Images => Icon::Image,
        DedupType::Design => Icon::Accent,
        DedupType::Videos => Icon::KfVideos,
        DedupType::Documents => Icon::KfDocuments,
        DedupType::Archives => Icon::FtArchive,
    }
}

fn is_cloud_placeholder(path: &std::path::Path) -> bool {
    crate::platform::sys::is_cloud_placeholder(path)
}

fn file_identity(path: &std::path::Path) -> Option<(u64, u64)> {
    crate::platform::sys::file_identity(path)
}

enum ScanMsg {
    Progress(DedupProgress),
    Done(Vec<DupGroup>),
}

impl DedupView {
    fn new(root: PathBuf, services: Services, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        let subs = crate::redraw::follow(Stores::SETTINGS, cx);
        let mut view = Self {
            root,
            services,
            focus,
            scroll: UniformListScrollHandle::new(),
            scrollbar_drag: ScrollbarDrag::default(),
            file_type: DedupType::All,
            progress: DedupProgress::default(),
            scanning: false,
            deleting: false,
            cancel: Arc::new(AtomicBool::new(false)),
            groups: Vec::new(),
            rows: Vec::new(),
            selected: HashSet::new(),
            selected_bytes: 0,
            reclaimable_bytes: 0,
            notice: None,
            scan_task: None,
            delete_task: None,
            _subs: subs,
        };
        view.start_scan(cx);
        view
    }

    fn rebuild_rows(&mut self) {
        self.rows.clear();
        for (gix, group) in self.groups.iter().enumerate() {
            self.rows.push(DedupRow::GroupHeader {
                gix,
                count: group.files.len(),
                size: group.size,
                reclaim: group.reclaimable_bytes(),
            });
            for (fix, file) in group.files.iter().enumerate() {
                let (name, parent) = split_display_path(&file.path);
                let kind = kind_for_path(&file.path, false);
                self.rows.push(DedupRow::File {
                    gix,
                    fix,
                    path: file.path.clone(),
                    name: name.into(),
                    parent: parent.into(),
                    kind,
                });
            }
        }
        self.reclaimable_bytes = self.groups.iter().map(DupGroup::reclaimable_bytes).sum();
        self.recompute_selected_bytes();
    }

    fn recompute_selected_bytes(&mut self) {
        self.selected_bytes = self
            .groups
            .iter()
            .flat_map(|g| g.files.iter())
            .filter(|f| self.selected.contains(&f.path))
            .map(|f| f.size)
            .sum();
    }

    fn start_scan(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Arc::clone(&cancel);
        self.scanning = true;
        self.groups.clear();
        self.rows.clear();
        self.selected.clear();
        self.selected_bytes = 0;
        self.reclaimable_bytes = 0;
        self.notice = None;
        self.progress = DedupProgress {
            phase: Some(DedupPhase::Scanning),
            ..DedupProgress::default()
        };
        let config = DedupConfig {
            roots: vec![self.root.clone()],
            min_size: 1024,
            file_type: self.file_type,
            skip_hidden: true,
        };
        let (tx, rx) = flume::unbounded::<ScanMsg>();
        spawn_thread("dedup-scan", move || {
            let groups = scan_duplicates(
                &config,
                &cancel,
                &is_cloud_placeholder,
                &file_identity,
                &mut |prog| {
                    let _ = tx.try_send(ScanMsg::Progress(prog));
                },
            );
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(ScanMsg::Done(groups));
            }
        });
        self.scan_task = Some(cx.spawn(async move |this, cx| {
            while let Ok(msg) = rx.recv_async().await {
                let stop = matches!(msg, ScanMsg::Done(_));
                let _ = this.update(cx, |this, cx| {
                    match msg {
                        ScanMsg::Progress(p) => this.progress = p,
                        ScanMsg::Done(groups) => {
                            this.scanning = false;
                            this.selected = select_deletions(&groups, &KeepRule::Newest)
                                .into_iter()
                                .collect();
                            this.groups = groups;
                            this.rebuild_rows();
                            this.progress.phase = Some(DedupPhase::Done);
                        }
                    }
                    cx.notify();
                });
                if stop {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn stop_scan(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        self.scanning = false;
        self.scan_task = None;
        cx.notify();
    }

    fn apply_rule(&mut self, rule: &KeepRule, cx: &mut Context<Self>) {
        self.selected = select_deletions(&self.groups, rule).into_iter().collect();
        self.recompute_selected_bytes();
        cx.notify();
    }

    fn toggle_path(&mut self, group_ix: usize, path: PathBuf, cx: &mut Context<Self>) {
        let size = self.groups.get(group_ix).map_or(0, |g| g.size);
        if self.selected.remove(&path) {
            self.selected_bytes = self.selected_bytes.saturating_sub(size);
            cx.notify();
            return;
        }
        // Safety invariant: never allow checking the last remaining unchecked copy in a group.
        if let Some(group) = self.groups.get(group_ix) {
            let unchecked_after = group
                .files
                .iter()
                .filter(|f| f.path != path && !self.selected.contains(&f.path))
                .count();
            if unchecked_after == 0 {
                return;
            }
        }
        if self.selected.insert(path) {
            self.selected_bytes = self.selected_bytes.saturating_add(size);
        }
        cx.notify();
    }

    fn recycle_selected(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.deleting || self.selected.is_empty() {
            return;
        }
        let targets: Vec<PathBuf> = self.selected.iter().cloned().collect();
        self.deleting = true;
        self.notice = None;
        let shell = Arc::clone(&self.services.shell);
        let owner = crate::shell::window_ref(window);
        let (tx, rx) = flume::bounded::<(Vec<PathBuf>, usize)>(1);
        spawn_thread("dedup-recycle", move || {
            let mut removed = Vec::new();
            let mut failed = 0usize;
            for chunk in targets.chunks(64) {
                let op = crate::shell::FileOp::Delete {
                    paths: chunk.to_vec(),
                    recycle: true,
                };
                match shell.file_op(&op, owner) {
                    Ok(crate::shell::OpOutcome::Done) => {
                        removed.extend(chunk.iter().cloned());
                    }
                    Ok(crate::shell::OpOutcome::Cancelled) => {
                        for p in chunk {
                            if !p.exists() {
                                removed.push(p.clone());
                            }
                        }
                        break;
                    }
                    Err(_) => {
                        for p in chunk {
                            if p.exists() {
                                failed += 1;
                            } else {
                                removed.push(p.clone());
                            }
                        }
                    }
                }
            }
            let _ = tx.send((removed, failed));
        });
        self.delete_task = Some(cx.spawn(async move |this, cx| {
            let Ok((removed, failed)) = rx.recv_async().await else {
                return;
            };
            let dropped: HashSet<PathBuf> = removed.into_iter().collect();
            let _ = this.update(cx, |this, cx| {
                this.deleting = false;
                if failed > 0 {
                    this.notice =
                        Some(t!("dedup.recycle_partial_error", count = failed).into_owned());
                }
                if !dropped.is_empty() {
                    this.selected.retain(|p| !dropped.contains(p));
                    for group in &mut this.groups {
                        group.files.retain(|f| !dropped.contains(&f.path));
                    }
                    this.groups.retain(|g| g.files.len() >= 2);
                    this.rebuild_rows();
                    this.progress.groups_found = this.groups.len();
                    this.progress.reclaimable_bytes = this.reclaimable_bytes;
                    cx.emit(DedupPageEvent::Recycled);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
}

impl DedupView {
    fn status_line(&self) -> String {
        if self.scanning {
            match self.progress.phase {
                Some(DedupPhase::Sampling | DedupPhase::Verifying) => t!(
                    "dedup.hashing",
                    done = self.progress.hashed_files,
                    total = self.progress.candidates
                )
                .into_owned(),
                _ => t!("dedup.scanning", count = self.progress.scanned_files).into_owned(),
            }
        } else if self.groups.is_empty() {
            t!("dedup.none_found").into_owned()
        } else {
            t!(
                "dedup.summary",
                groups = self.groups.len(),
                size = format_size(self.reclaimable_bytes)
            )
            .into_owned()
        }
    }

    fn render_header(&self, status_line: &str, cx: &mut Context<Self>) -> AnyElement {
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
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::s_8())
                            .child(
                                svg()
                                    .path(Icon::Copy.path())
                                    .size(theme::icon())
                                    .text_color(theme::signal()),
                            )
                            .child(
                                div()
                                    .text_size(theme::fs_15())
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme::text())
                                    .child(t!("dedup.title").into_owned()),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme::fs_12())
                            .text_color(theme::text_subtle())
                            .truncate()
                            .child(format!("{}  ·  {status_line}", self.root.display())),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(theme::s_8())
                    .child(if self.scanning {
                        Button::new("dedup-stop", t!("dedup.stop"))
                            .size(ButtonSize::Regular)
                            .variant(ButtonVariant::Subtle)
                            .icon(Icon::Close)
                            .key_stop()
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.stop_scan(cx);
                            }))
                    } else {
                        Button::new("dedup-scan", t!("dedup.scan"))
                            .size(ButtonSize::Regular)
                            .variant(ButtonVariant::Primary)
                            .icon(Icon::Refresh)
                            .key_stop()
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.start_scan(cx);
                            }))
                    })
                    .child(
                        IconButton::new("dedup-close", Icon::Close, t!("window.close"))
                            .size(IconButtonSize::Medium)
                            .key_stop()
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                cx.emit(DedupPageEvent::Close);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let sel_count = self.selected.len();
        let sel_size = format_size(self.selected_bytes);
        div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme::s_8())
            .px(theme::s_16())
            .py(theme::s_8())
            .border_b_1()
            .border_color(theme::line())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(theme::s_4())
                    .children(DedupType::ALL.into_iter().enumerate().map(|(ix, kind)| {
                        let active = self.file_type == kind;
                        Button::new(("dedup-type", ix), dedup_type_label(kind))
                            .size(ButtonSize::Small)
                            .icon(dedup_type_icon(kind))
                            .key_stop()
                            .variant(if active {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Quiet
                            })
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                if this.file_type != kind {
                                    this.file_type = kind;
                                    this.start_scan(cx);
                                }
                            }))
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(theme::s_6())
                    .when(!self.groups.is_empty(), |d| {
                        d.child(
                            Button::new("dedup-keep-newest", t!("dedup.keep_newest"))
                                .size(ButtonSize::Small)
                                .icon(Icon::Clock)
                                .variant(ButtonVariant::Subtle)
                                .key_stop()
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.apply_rule(&KeepRule::Newest, cx);
                                })),
                        )
                        .child(
                            Button::new("dedup-keep-oldest", t!("dedup.keep_oldest"))
                                .size(ButtonSize::Small)
                                .icon(Icon::History)
                                .variant(ButtonVariant::Subtle)
                                .key_stop()
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.apply_rule(&KeepRule::Oldest, cx);
                                })),
                        )
                        .child(
                            Button::new("dedup-keep-short", t!("dedup.keep_shortest"))
                                .size(ButtonSize::Small)
                                .icon(Icon::Folder)
                                .variant(ButtonVariant::Subtle)
                                .key_stop()
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.apply_rule(&KeepRule::ShortestPath, cx);
                                })),
                        )
                        .child(
                            Button::new(
                                "dedup-recycle",
                                t!("dedup.recycle_selected", count = sel_count, size = sel_size),
                            )
                            .size(ButtonSize::Small)
                            .icon(Icon::Trash)
                            .variant(ButtonVariant::Danger)
                            .disabled(sel_count == 0 || self.deleting)
                            .key_stop()
                            .on_click(cx.listener(
                                |this, _: &ClickEvent, window, cx| {
                                    this.recycle_selected(window, cx);
                                },
                            )),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let row_h = theme::scaled_px(44.);
        range
            .filter_map(|ix| self.rows.get(ix).map(|row| (ix, row)))
            .map(|(ix, row)| match row {
                DedupRow::GroupHeader {
                    gix,
                    count,
                    size,
                    reclaim,
                } => Self::render_group_header(ix, *gix, *count, *size, *reclaim, row_h),
                DedupRow::File {
                    gix,
                    fix,
                    path,
                    name,
                    parent,
                    kind,
                } => self.render_file_row(ix, *gix, *fix, path, name, parent, *kind, row_h, cx),
            })
            .collect()
    }

    fn render_group_header(
        ix: usize,
        gix: usize,
        count: usize,
        size: u64,
        reclaim: u64,
        row_h: gpui::Pixels,
    ) -> AnyElement {
        let header_size = format_size(size);
        let reclaim_str = format_size(reclaim);
        div()
            .id(("dedup-hdr", ix))
            .h(row_h)
            .w_full()
            .pt(theme::s_8())
            .flex()
            .items_end()
            .child(
                div()
                    .w_full()
                    .h(theme::scaled_px(32.))
                    .px(theme::s_12())
                    .flex()
                    .items_center()
                    .justify_between()
                    .rounded(theme::r_8())
                    .border_1()
                    .border_color(theme::line())
                    .bg(theme::frame())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::s_8())
                            .child(
                                svg()
                                    .path(Icon::Copy.path())
                                    .size(theme::icon_sm())
                                    .text_color(theme::text_subtle()),
                            )
                            .child(
                                div()
                                    .text_size(theme::fs_12())
                                    .font_weight(theme::FW_STRONG)
                                    .text_color(theme::text_muted())
                                    .child(format!("#{}  ·  {count} × {header_size}", gix + 1)),
                            ),
                    )
                    .child(
                        div()
                            .px(theme::s_6())
                            .py(theme::s_2())
                            .rounded(theme::r_4())
                            .bg(theme::signal_wash())
                            .text_size(theme::fs_11())
                            .text_color(theme::text())
                            .child(format!("+{reclaim_str}")),
                    ),
            )
            .into_any_element()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "row index, group/file indices, path metadata, fixed row height, and GPUI context"
    )]
    fn render_file_row(
        &self,
        ix: usize,
        gix: usize,
        fix: usize,
        path: &std::path::Path,
        name: &SharedString,
        parent: &SharedString,
        kind: FileKind,
        row_h: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let checked = self.selected.contains(path);
        let toggle_path = path.to_path_buf();
        let reveal_path = path.to_path_buf();
        let weak = cx.entity().downgrade();
        let _ = fix;
        div()
            .id(("dedup-file", ix))
            .h(row_h)
            .w_full()
            .flex()
            .items_center()
            .gap(theme::s_8())
            .px(theme::s_12())
            .rounded(theme::r_8())
            .bg(if checked {
                theme::danger_surface()
            } else {
                theme::paper()
            })
            .hover(|s| s.bg(theme::wash()))
            .child(
                Checkbox::new(("dedup-cb", ix), name.clone(), checked)
                    .key_stop()
                    .child(div())
                    .on_toggle(move |_, _, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.toggle_path(gix, toggle_path.clone(), cx);
                        });
                    }),
            )
            .child(div().flex_none().child(kind_icon(kind, theme::icon())))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .child(
                        div()
                            .text_size(theme::fs_13())
                            .text_color(if checked {
                                theme::danger()
                            } else {
                                theme::text()
                            })
                            .truncate()
                            .child(name.clone()),
                    )
                    .child(
                        div()
                            .text_size(theme::fs_11())
                            .text_color(theme::text_subtle())
                            .truncate()
                            .child(parent.clone()),
                    ),
            )
            .child(
                Button::new(("dedup-reveal", ix), t!("catalog.reveal"))
                    .size(ButtonSize::Small)
                    .icon(Icon::Folder)
                    .variant(ButtonVariant::Quiet)
                    .key_stop()
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.emit(DedupPageEvent::Reveal(reveal_path.clone()));
                    })),
            )
            .into_any_element()
    }
}

impl Render for DedupView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let status_line = self.status_line();
        let body: AnyElement = if self.rows.is_empty() {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(theme::s_8())
                .child(
                    svg()
                        .path(if self.scanning {
                            Icon::Search.path()
                        } else {
                            Icon::Copy.path()
                        })
                        .size(theme::icon_empty())
                        .text_color(theme::text_subtle()),
                )
                .child(
                    div()
                        .text_size(theme::fs_13())
                        .text_color(theme::text_subtle())
                        .child(status_line.clone()),
                )
                .into_any_element()
        } else {
            let list = uniform_list(
                "dedup-rows",
                self.rows.len(),
                cx.processor(|this, range: Range<usize>, _, cx| this.render_rows(range, cx)),
            )
            .track_scroll(&self.scroll)
            .px(theme::s_16())
            .pb(theme::s_16())
            .flex_1();
            div()
                .relative()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(list)
                .child(crate::scrollbar::scrollbar(
                    self.scroll.0.borrow().base_handle.clone(),
                    Rc::clone(&self.scrollbar_drag),
                ))
                .into_any_element()
        };

        div()
            .id("dedup-page")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|_, e: &KeyDownEvent, _, cx| {
                if e.keystroke.key == "escape" {
                    cx.stop_propagation();
                    cx.emit(DedupPageEvent::Close);
                }
            }))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::paper())
            .child(self.render_header(&status_line, cx))
            .child(self.render_toolbar(cx))
            .when_some(self.notice.clone(), |d, notice| {
                use crate::a11y::A11yExt as _;
                d.child(
                    div()
                        .id("dedup-notice")
                        .a11y_live(gpui::Role::Alert, notice.clone())
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(theme::s_8())
                        .px(theme::s_16())
                        .py(theme::s_8())
                        .bg(theme::danger_surface())
                        .text_size(theme::fs_12())
                        .text_color(theme::text())
                        .child(crate::assets::tinted(
                            Icon::Warning,
                            theme::icon_sm(),
                            theme::danger(),
                        ))
                        .child(notice),
                )
            })
            .child(body)
    }
}

/// Active Duplicate Finder page held by [`super::pages::Pages`].
pub(super) struct DedupPage {
    pub(super) view: Entity<DedupView>,
    pub(super) owner: super::pages::Owner,
    _events: Subscription,
}

impl Workspace {
    /// Whether the active tab is showing the Duplicate Finder page.
    pub(super) fn dedup_open(&self) -> bool {
        self.pages
            .dedup
            .as_ref()
            .is_some_and(|p| self.shows(&p.owner))
    }

    pub(super) fn dedup_focus(&self, cx: &App) -> Option<FocusHandle> {
        self.pages.dedup.as_ref().map(|p| p.view.focus_handle(cx))
    }

    /// Opens the BLAKE3 Duplicate Finder page for `root`.
    pub(super) fn open_dedup_page(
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
        let view = cx.new(|cx| DedupView::new(root, services, cx));
        let events = cx.subscribe_in(&view, window, Self::on_dedup_page_event);
        let focus = view.focus_handle(cx);
        self.pages.dedup = Some(DedupPage {
            view,
            owner: self.owner_here(new_tab, cx),
            _events: events,
        });
        window.focus(&focus, cx);
        cx.notify();
    }

    fn on_dedup_page_event(
        &mut self,
        _: &Entity<DedupView>,
        event: &DedupPageEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            DedupPageEvent::Reveal(path) => {
                self.pages.dedup = None;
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
            DedupPageEvent::Recycled => {
                let views: Vec<_> = self
                    .tabs
                    .iter()
                    .flat_map(|t| t.panes.iter().map(|p| p.view.clone()))
                    .collect();
                for view in views {
                    view.update(cx, crate::explorer::Explorer::reload);
                }
            }
            DedupPageEvent::Close => {
                if let Some(page) = self.pages.dedup.take() {
                    self.dismiss_page(&page.owner, window, cx);
                }
            }
        }
    }

    /// Renders the Duplicate Finder page if owned by the active tab.
    pub(super) fn render_dedup_page(&self) -> Option<AnyElement> {
        let page = self.pages.dedup.as_ref().filter(|p| self.shows(&p.owner))?;
        Some(page.view.clone().into_any_element())
    }
}
