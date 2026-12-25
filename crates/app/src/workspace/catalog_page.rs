// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Unified tab page for browsing a Color Tag, a Manual Collection, or a Smart Folder.
//!
//! All filesystem metadata probes and smart-folder evaluations run on background threads with
//! cancellation; the UI thread renders a virtualized [`uniform_list`] over a cached `Arc<[ResolvedRow]>`
//! without per-frame filtering or cloning.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arke_catalog::store::{
    CollectionId, CollectionKind, SmartScope, TagColor, modified_unix, split_display_path,
};
use arke_core::filetype::{FileKind, kind_for_path};
use arke_core::filter::QueryMatcher;
use arke_core::format::format_size;
use arke_core::index_query::Query;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable, KeyDownEvent,
    MouseButton, MouseDownEvent, Render, SharedString, Subscription, Task, UniformListScrollHandle,
    Window, div, prelude::*, uniform_list,
};
use rust_i18n::t;

use super::Workspace;
use crate::assets::Icon;
use crate::catalog_store::CatalogStore;
use crate::components::{Button, ButtonSize, ButtonVariant, IconButton, IconButtonSize, field};
use crate::explorer::{Services, kind_icon, spawn_thread};
use crate::global_search::GlobalSearch;
use crate::redraw::Stores;
use crate::scrollbar::ScrollbarDrag;
use crate::text_input::{InputEvent, TextInput};
use crate::theme;

/// What a [`CatalogView`] displays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CatalogSource {
    /// A manual collection or dynamic smart folder.
    Collection(CollectionId),
    /// A resolved Windows Library (`.library-ms`) aggregating one or more folders.
    Library { name: String, folders: Vec<PathBuf> },
}

/// One resolved row shown in the catalog page.
#[derive(Clone, Debug)]
struct ResolvedRow {
    path: PathBuf,
    name: SharedString,
    parent: SharedString,
    kind: FileKind,
    is_dir: bool,
    size: u64,
    modified: i64,
    exists: bool,
    note: Option<SharedString>,
}

/// Events sent from [`CatalogView`] back to [`Workspace`].
pub(super) enum CatalogPageEvent {
    /// Open a folder in the active pane, or launch a file via the shell.
    Open { path: PathBuf, is_dir: bool },
    /// Reveal `path` inside its parent folder in the active pane.
    Reveal(PathBuf),
    /// Close this catalog page.
    Close,
}

/// GPUI entity rendering one Tag, Manual Collection, or Smart Folder.
pub(super) struct CatalogView {
    source: CatalogSource,
    services: Services,
    focus: FocusHandle,
    filter: Entity<TextInput>,
    scroll: UniformListScrollHandle,
    scrollbar_drag: ScrollbarDrag,
    rows: Vec<ResolvedRow>,
    visible: Arc<[ResolvedRow]>,
    notice: Option<String>,
    loading: bool,
    serial: u64,
    cancel: Arc<AtomicBool>,
    load_task: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl gpui::EventEmitter<CatalogPageEvent> for CatalogView {}

impl Focusable for CatalogView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Drop for CatalogView {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl CatalogView {
    fn new(
        source: CatalogSource,
        services: Services,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let placeholder = t!("catalog.filter_placeholder").into_owned();
        let filter = cx.new(|cx| TextInput::new(placeholder, cx).key_stop());
        let mut subs = crate::redraw::follow(Stores::SETTINGS, cx);
        subs.push(
            cx.subscribe_in(&filter, window, |this, _, event, window, cx| match event {
                InputEvent::Changed | InputEvent::Confirm => {
                    this.rebuild_visible(cx);
                    cx.notify();
                }
                InputEvent::Cancel => {
                    this.handle_escape(window, cx);
                }
            }),
        );
        let store = CatalogStore::global(cx);
        subs.push(cx.observe(&store, |this, _, cx| {
            this.refresh(cx);
        }));
        let mut view = Self {
            source,
            services,
            focus,
            filter,
            scroll: UniformListScrollHandle::new(),
            scrollbar_drag: ScrollbarDrag::default(),
            rows: Vec::new(),
            visible: Arc::from([]),
            notice: None,
            loading: false,
            serial: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            load_task: None,
            _subs: subs,
        };
        view.refresh(cx);
        view
    }

    fn handle_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.filter.read(cx).committed_text().is_empty() {
            cx.emit(CatalogPageEvent::Close);
        } else {
            self.filter
                .update(cx, |inp, cx| inp.set_text(String::new(), cx));
            self.rebuild_visible(cx);
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    /// Recomputes the cached visible slice only when `rows` or the filter input changes.
    fn rebuild_visible(&mut self, cx: &App) {
        let needle = self.filter.read(cx).committed_text().trim().to_lowercase();
        if needle.is_empty() {
            self.visible = Arc::from(self.rows.as_slice());
            return;
        }
        let filtered: Vec<ResolvedRow> = self
            .rows
            .iter()
            .filter(|r| {
                r.name.to_lowercase().contains(&needle)
                    || r.parent.to_lowercase().contains(&needle)
                    || r.note
                        .as_deref()
                        .is_some_and(|n| n.to_lowercase().contains(&needle))
            })
            .cloned()
            .collect();
        self.visible = Arc::from(filtered);
    }

    /// Title and accent color for this view's header & tab.
    fn header_info(&self, cx: &App) -> (String, TagColor, Option<String>) {
        match &self.source {
            CatalogSource::Library { name, folders } => {
                let sub = t!("win_library.folder_count", count = folders.len()).into_owned();
                (name.clone(), TagColor::Amber, Some(sub))
            }
            CatalogSource::Collection(id) => {
                let Some(store) = CatalogStore::try_global(cx) else {
                    return (t!("catalog.collections").into_owned(), TagColor::Blue, None);
                };
                store.read(cx).data().collection(*id).map_or_else(
                    || (t!("catalog.collections").into_owned(), TagColor::Blue, None),
                    |col| {
                        let sub = match &col.kind {
                            CollectionKind::Manual { .. } => None,
                            CollectionKind::Smart { query, scope } => {
                                let scope_txt = match scope {
                                    SmartScope::AllDrives => {
                                        t!("catalog.smart_scope_all").into_owned()
                                    }
                                    SmartScope::Folder { path } => path.display().to_string(),
                                };
                                Some(format!("{query}  ·  {scope_txt}"))
                            }
                        };
                        (col.name.clone(), col.color, sub)
                    },
                )
            }
        }
    }

    fn next_cancel(&mut self) -> Arc<AtomicBool> {
        self.cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Arc::clone(&cancel);
        cancel
    }

    /// Shared background row loader enforcing `serial` freshness and rebuilding the cached slice.
    fn spawn_rows_load(
        &mut self,
        serial: u64,
        thread_name: &'static str,
        work: impl FnOnce() -> Vec<ResolvedRow> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.loading = true;
        self.notice = None;
        let (tx, rx) = flume::bounded::<Vec<ResolvedRow>>(1);
        spawn_thread(thread_name, move || {
            let _ = tx.send(work());
        });
        self.load_task = Some(cx.spawn(async move |this, cx| {
            let Ok(rows) = rx.recv_async().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.serial != serial {
                    return;
                }
                this.rows = rows;
                this.rebuild_visible(cx);
                this.loading = false;
                cx.notify();
            });
        }));
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.serial += 1;
        let serial = self.serial;
        let cancel = self.next_cancel();
        match &self.source {
            CatalogSource::Library { folders, .. } => {
                let folders = folders.clone();
                let snapshot = CatalogStore::try_global(cx).map(|s| s.read(cx).snapshot());
                self.spawn_rows_load(
                    serial,
                    "win-library-load",
                    move || load_library_rows(&folders, snapshot.as_deref(), &cancel),
                    cx,
                );
                return;
            }
            CatalogSource::Collection(_) => {}
        }
        let Some(store) = CatalogStore::try_global(cx) else {
            self.rows.clear();
            self.visible = Arc::from([]);
            self.loading = false;
            cx.notify();
            return;
        };
        let snapshot = store.read(cx).snapshot();
        match &self.source {
            CatalogSource::Collection(id) => {
                let Some(col) = snapshot.collection(*id) else {
                    cx.emit(CatalogPageEvent::Close);
                    return;
                };
                match &col.kind {
                    CollectionKind::Manual { items } => {
                        let paths = items.clone();
                        self.spawn_rows_load(
                            serial,
                            "catalog-resolve",
                            move || {
                                paths
                                    .into_iter()
                                    .map(|path| resolve_one(path, &snapshot))
                                    .collect()
                            },
                            cx,
                        );
                    }
                    CollectionKind::Smart { query, scope } => {
                        self.evaluate_smart_bg(
                            serial,
                            query.clone(),
                            scope.clone(),
                            snapshot,
                            cancel,
                            cx,
                        );
                    }
                }
            }
            CatalogSource::Library { .. } => {}
        }
    }

    fn evaluate_smart_bg(
        &mut self,
        serial: u64,
        query_text: String,
        scope: SmartScope,
        snapshot: Arc<arke_catalog::store::CatalogData>,
        cancel: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        let clock = crate::platform::sys::clock();
        let parsed = Query::parse(&query_text, clock);

        // Queries with `tag:` or `note:` evaluate directly over catalog items off-thread.
        if parsed.has_catalog_filters() {
            self.spawn_rows_load(
                serial,
                "smart-catalog",
                move || evaluate_catalog_smart(&parsed, &scope, &snapshot),
                cx,
            );
            return;
        }

        // Folder-scoped smart folders walk on a background thread with cancellation.
        if let SmartScope::Folder { path: root } = scope {
            self.spawn_rows_load(
                serial,
                "smart-folder",
                move || walk_smart_folder(&root, &parsed, &snapshot, &cancel, 1000),
                cx,
            );
            return;
        }

        // AllDrives smart folder: query GlobalSearch index if enabled.
        self.loading = true;
        self.notice = None;
        let search = GlobalSearch::global(cx).and_then(|g| {
            let g = g.read(cx);
            g.enabled()
                .then(|| {
                    g.search(
                        query_text.clone(),
                        500,
                        false,
                        arke_core::index_query::BestBy::default(),
                        cx,
                    )
                })
                .flatten()
        });
        let Some(search) = search else {
            self.rows.clear();
            self.visible = Arc::from([]);
            self.notice = Some(t!("catalog.index_disabled_hint").into_owned());
            self.loading = false;
            cx.notify();
            return;
        };
        self.load_task = Some(cx.spawn(async move |this, cx| {
            let found = search.await;
            let rows: Vec<ResolvedRow> = found
                .exact
                .into_iter()
                .map(|hit| {
                    let (name, parent) = split_display_path(&hit.path);
                    let kind = kind_for_path(&hit.path, hit.is_dir);
                    let note = snapshot.note_for(&hit.path).map(SharedString::from);
                    ResolvedRow {
                        path: hit.path,
                        name: name.into(),
                        parent: parent.into(),
                        kind,
                        is_dir: hit.is_dir,
                        size: hit.size,
                        modified: 0,
                        exists: true,
                        note,
                    }
                })
                .collect();
            let _ = this.update(cx, |this, cx| {
                if this.serial == serial {
                    this.rows = rows;
                    this.rebuild_visible(cx);
                    this.loading = false;
                    cx.notify();
                }
            });
        }));
    }

    fn remove_item(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let store = CatalogStore::global(cx);
        match &self.source {
            CatalogSource::Collection(id) => {
                let id = *id;
                store.update(cx, |cat, cx| {
                    cat.remove_from_collection(id, &[path], cx);
                });
            }
            CatalogSource::Library { .. } => {}
        }
    }

    fn open_row(&self, path: PathBuf, is_dir: bool, cx: &mut Context<Self>) {
        if is_dir {
            cx.emit(CatalogPageEvent::Open { path, is_dir: true });
        } else {
            let shell = Arc::clone(&self.services.shell);
            spawn_thread("catalog-open", move || {
                let _ = shell.open(&path, None);
            });
        }
    }
}

fn resolve_one(path: PathBuf, snapshot: &arke_catalog::store::CatalogData) -> ResolvedRow {
    let (name, parent) = split_display_path(&path);
    let note = snapshot.note_for(&path).map(SharedString::from);
    if let Ok(meta) = std::fs::metadata(&path) {
        let is_dir = meta.is_dir();
        let kind = kind_for_path(&path, is_dir);
        ResolvedRow {
            path,
            name: name.into(),
            parent: parent.into(),
            kind,
            is_dir,
            size: if is_dir { 0 } else { meta.len() },
            modified: modified_unix(&meta),
            exists: true,
            note,
        }
    } else {
        let kind = kind_for_path(&path, false);
        ResolvedRow {
            path,
            name: name.into(),
            parent: parent.into(),
            kind,
            is_dir: false,
            size: 0,
            modified: 0,
            exists: false,
            note,
        }
    }
}

/// Lists direct items across every member folder of a Windows Library (folders first, then natural
/// name order). Runs on a background thread.
fn load_library_rows(
    folders: &[PathBuf],
    snapshot: Option<&arke_catalog::store::CatalogData>,
    cancel: &AtomicBool,
) -> Vec<ResolvedRow> {
    let mut rows = Vec::new();
    for folder in folders {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(rd) = std::fs::read_dir(folder) else {
            continue;
        };
        for entry in rd.flatten() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let path = entry.path();
            let (name, parent) = split_display_path(&path);
            let note = snapshot
                .and_then(|s| s.note_for(&path))
                .map(SharedString::from);
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let is_dir = meta.is_dir();
            let kind = kind_for_path(&path, is_dir);
            rows.push(ResolvedRow {
                path,
                name: name.into(),
                parent: parent.into(),
                kind,
                is_dir,
                size: if is_dir { 0 } else { meta.len() },
                modified: modified_unix(&meta),
                exists: true,
                note,
            });
        }
    }
    rows.sort_by(|a, b| {
        b.is_dir.cmp(&a.is_dir).then_with(|| {
            arke_core::sort::natural_cmp(&a.name.to_lowercase(), &b.name.to_lowercase())
        })
    });
    rows
}

fn evaluate_catalog_smart(
    parsed: &Query,
    scope: &SmartScope,
    snapshot: &arke_catalog::store::CatalogData,
) -> Vec<ResolvedRow> {
    let note_needle = parsed.note_needle().unwrap_or("");
    let mut matcher = QueryMatcher::from_query(parsed);
    let mut out = Vec::new();
    for meta in snapshot.items.values() {
        if let SmartScope::Folder { path: root } = scope
            && !arke_core::path::is_within(&meta.path, root)
        {
            continue;
        }
        if !snapshot.matches_note_filter(&meta.path, note_needle) {
            continue;
        }
        let row = resolve_one(meta.path.clone(), snapshot);
        if !matcher.is_empty() {
            let path_str = row.path.to_string_lossy();
            if !matcher.matches(&row.name, &path_str) {
                continue;
            }
        }
        if parsed.accepts(&row.name, row.is_dir, row.size, row.modified) {
            out.push(row);
        }
    }
    out
}

fn walk_smart_folder(
    root: &Path,
    parsed: &Query,
    snapshot: &arke_catalog::store::CatalogData,
    cancel: &AtomicBool,
    limit: usize,
) -> Vec<ResolvedRow> {
    let mut matcher = QueryMatcher::from_query(parsed);
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) || out.len() >= limit {
            break;
        }
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            if cancel.load(Ordering::Relaxed) || out.len() >= limit {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = ft.is_dir();
            if is_dir && !arke_core::index::is_skipped_dir(&name) {
                stack.push(path.clone());
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let size = if is_dir { 0 } else { meta.len() };
            let modified = modified_unix(&meta);
            if !parsed.accepts(&name, is_dir, size, modified) {
                continue;
            }
            if !matcher.is_empty() {
                let path_str = path.to_string_lossy();
                if !matcher.matches(&name, &path_str) {
                    continue;
                }
            }
            let parent = path.parent().map_or_default(|p| p.display().to_string());
            let kind = kind_for_path(&path, is_dir);
            let note = snapshot.note_for(&path).map(SharedString::from);
            out.push(ResolvedRow {
                path,
                name: name.into(),
                parent: parent.into(),
                kind,
                is_dir,
                size,
                modified,
                exists: true,
                note,
            });
        }
    }
    out
}

impl CatalogView {
    fn render_header(
        &self,
        title: String,
        color: TagColor,
        subtitle: Option<String>,
        count: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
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
                    .items_center()
                    .gap(theme::s_8())
                    .min_w_0()
                    .child(
                        div()
                            .size(theme::s_12())
                            .flex_none()
                            .rounded(theme::R_FULL)
                            .bg(theme::tag_dot(color.key())),
                    )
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
                                        div()
                                            .text_size(theme::fs_15())
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme::text())
                                            .truncate()
                                            .child(title),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme::fs_12())
                                            .text_color(theme::text_subtle())
                                            .child(if self.loading {
                                                t!("catalog.loading").into_owned()
                                            } else {
                                                t!("catalog.items_count", count = count)
                                                    .into_owned()
                                            }),
                                    ),
                            )
                            .when_some(subtitle, |d, sub| {
                                d.child(
                                    div()
                                        .text_size(theme::fs_12())
                                        .text_color(theme::text_subtle())
                                        .truncate()
                                        .child(sub),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(theme::s_8())
                    .child(
                        div()
                            .w(theme::scaled_px(220.))
                            .child(field(&self.filter, window, cx)),
                    )
                    .child(
                        IconButton::new("catalog-refresh", Icon::Refresh, t!("nav.refresh"))
                            .size(IconButtonSize::Medium)
                            .key_stop()
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.refresh(cx);
                            })),
                    )
                    .child(
                        IconButton::new("catalog-close", Icon::Close, t!("window.close"))
                            .size(IconButtonSize::Medium)
                            .key_stop()
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                cx.emit(CatalogPageEvent::Close);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_rows(
        &self,
        range: Range<usize>,
        can_remove: bool,
        remove_tip: &str,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let row_h = theme::scaled_px(50.);
        range
            .filter_map(|ix| self.visible.get(ix).map(|row| (ix, row)))
            .map(|(ix, row)| Self::render_row(ix, row, can_remove, remove_tip, row_h, cx))
            .collect()
    }

    fn render_row(
        ix: usize,
        row: &ResolvedRow,
        can_remove: bool,
        remove_tip: &str,
        row_h: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use crate::a11y::A11yExt as _;
        let open_path = row.path.clone();
        let is_dir = row.is_dir;
        let exists = row.exists;
        let sub_text = match &row.note {
            Some(note) if !note.is_empty() => format!("{}  ·  {note}", row.parent),
            _ => row.parent.to_string(),
        };
        div()
            .id(("cat-row", ix))
            .a11y(gpui::Role::ListItem, row.name.clone())
            .flex_none()
            .h(row_h)
            .flex()
            .items_center()
            .gap(theme::s_8())
            .px(theme::s_8())
            .rounded(theme::r_8())
            .hover(|s| s.bg(theme::wash()))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    if ev.click_count >= 2 && exists {
                        this.open_row(open_path.clone(), is_dir, cx);
                    }
                }),
            )
            .child(div().flex_none().child(kind_icon(row.kind, theme::icon())))
            .child(Self::render_row_labels(row, sub_text))
            .children(Self::render_row_trailing(
                ix, row, can_remove, remove_tip, cx,
            ))
            .into_any_element()
    }

    fn render_row_labels(row: &ResolvedRow, sub_text: String) -> AnyElement {
        let exists = row.exists;
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .justify_center()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_6())
                    .child(
                        div()
                            .text_size(theme::fs_13())
                            .text_color(if exists {
                                theme::text()
                            } else {
                                theme::text_subtle()
                            })
                            .truncate()
                            .child(row.name.clone()),
                    )
                    .when(!exists, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .px(theme::s_4())
                                .py(theme::s_2())
                                .rounded(theme::r_4())
                                .bg(theme::danger_surface())
                                .text_size(theme::fs_11())
                                .text_color(theme::danger())
                                .child(t!("catalog.missing_on_disk").into_owned()),
                        )
                    }),
            )
            .child(
                div()
                    .text_size(theme::fs_11())
                    .text_color(theme::text_subtle())
                    .truncate()
                    .child(sub_text),
            )
            .into_any_element()
    }

    fn render_row_trailing(
        ix: usize,
        row: &ResolvedRow,
        can_remove: bool,
        remove_tip: &str,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut out = Vec::new();
        if !row.is_dir && row.exists {
            out.push(
                div()
                    .flex_none()
                    .text_size(theme::fs_12())
                    .text_color(theme::text_subtle())
                    .child(format_size(row.size))
                    .into_any_element(),
            );
        }
        if row.exists {
            let reveal_path = row.path.clone();
            out.push(
                Button::new(("cat-reveal", ix), t!("catalog.reveal"))
                    .size(ButtonSize::Small)
                    .variant(ButtonVariant::Quiet)
                    .key_stop()
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.emit(CatalogPageEvent::Reveal(reveal_path.clone()));
                    }))
                    .into_any_element(),
            );
        }
        if can_remove {
            let remove_path = row.path.clone();
            out.push(
                IconButton::new(("cat-rm", ix), Icon::Close, remove_tip.to_owned())
                    .size(IconButtonSize::Small)
                    .icon_color(theme::text_subtle())
                    .key_stop()
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.remove_item(remove_path.clone(), cx);
                    }))
                    .into_any_element(),
            );
        }
        out
    }

    fn render_library_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let CatalogSource::Library { folders, .. } = &self.source else {
            return None;
        };
        Some(
            div()
                .flex_none()
                .px(theme::s_16())
                .py(theme::s_8())
                .border_b_1()
                .border_color(theme::line())
                .bg(theme::frame())
                .flex()
                .flex_wrap()
                .items_center()
                .gap(theme::s_6())
                .children(folders.iter().enumerate().map(|(ix, folder)| {
                    let target = folder.clone();
                    let label = folder.display().to_string();
                    Button::new(("lib-folder", ix), label)
                        .size(ButtonSize::Small)
                        .variant(ButtonVariant::Quiet)
                        .key_stop()
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            cx.emit(CatalogPageEvent::Open {
                                path: target.clone(),
                                is_dir: true,
                            });
                        }))
                }))
                .into_any_element(),
        )
    }
}

impl Render for CatalogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, color, subtitle) = self.header_info(cx);
        let can_remove = match &self.source {
            CatalogSource::Collection(id) => CatalogStore::try_global(cx).is_some_and(|s| {
                s.read(cx)
                    .data()
                    .collection(*id)
                    .is_some_and(|c| matches!(c.kind, CollectionKind::Manual { .. }))
            }),
            CatalogSource::Library { .. } => false,
        };
        let remove_tip = match &self.source {
            CatalogSource::Collection(_) => t!("catalog.remove_from_collection").into_owned(),
            CatalogSource::Library { .. } => String::new(),
        };
        let library_bar = self.render_library_bar(cx);
        let count = self.visible.len();
        let body: AnyElement = if count == 0 && !self.loading {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(theme::fs_13())
                .text_color(theme::text_subtle())
                .child(t!("catalog.empty").into_owned())
                .into_any_element()
        } else {
            let list = uniform_list(
                "catalog-list",
                count,
                cx.processor(move |this, range: Range<usize>, _, cx| {
                    this.render_rows(range, can_remove, &remove_tip, cx)
                }),
            )
            .track_scroll(&self.scroll)
            .px(theme::s_12())
            .py(theme::s_8())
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
            .id("catalog-page")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, window, cx| {
                if e.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.handle_escape(window, cx);
                }
            }))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::paper())
            .child(self.render_header(title, color, subtitle, count, window, cx))
            .children(library_bar)
            .when_some(self.notice.clone(), |d, notice| {
                d.child(
                    div()
                        .flex_none()
                        .px(theme::s_16())
                        .py(theme::s_8())
                        .border_b_1()
                        .border_color(theme::line())
                        .bg(theme::frame())
                        .text_size(theme::fs_12())
                        .text_color(theme::text_muted())
                        .child(notice),
                )
            })
            .child(body)
    }
}

/// Active catalog page held by [`super::pages::Pages`].
pub(super) struct CatalogPage {
    pub(super) view: Entity<CatalogView>,
    pub(super) title: String,
    pub(super) owner: super::pages::Owner,
    _events: Subscription,
}

impl Workspace {
    /// Whether the active tab is showing a Catalog page (Tag, Manual Collection, or Smart Folder).
    pub(super) fn catalog_open(&self) -> bool {
        self.pages
            .catalog
            .as_ref()
            .is_some_and(|p| self.shows(&p.owner))
    }

    pub(super) fn catalog_focus(&self, cx: &App) -> Option<FocusHandle> {
        self.pages.catalog.as_ref().map(|p| p.view.focus_handle(cx))
    }

    /// Opens a manual collection or smart folder in the current or a new tab.
    pub(super) fn open_catalog_collection(
        &mut self,
        id: CollectionId,
        new_tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_catalog_source(CatalogSource::Collection(id), new_tab, window, cx);
    }

    /// Opens a resolved Windows Library (`.library-ms`) aggregating multiple folders.
    pub(super) fn open_windows_library(
        &mut self,
        name: String,
        folders: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_catalog_source(CatalogSource::Library { name, folders }, false, window, cx);
    }

    fn open_catalog_source(
        &mut self,
        source: CatalogSource,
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
        let view = cx.new(|cx| CatalogView::new(source, services, window, cx));
        let (title, _, _) = view.read(cx).header_info(cx);
        let events = cx.subscribe_in(&view, window, Self::on_catalog_page_event);
        let focus = view.focus_handle(cx);
        self.pages.catalog = Some(CatalogPage {
            view,
            title,
            owner: self.owner_here(new_tab, cx),
            _events: events,
        });
        window.focus(&focus, cx);
        cx.notify();
    }

    fn on_catalog_page_event(
        &mut self,
        _: &Entity<CatalogView>,
        event: &CatalogPageEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            CatalogPageEvent::Open { path, is_dir: true } => {
                self.pages.catalog = None;
                let view = self.active_view().clone();
                view.update(cx, |e, cx| {
                    e.navigate(path.clone(), arke_core::NavKind::New, cx);
                });
                self.focus_active(window, cx);
                cx.notify();
            }
            CatalogPageEvent::Open { is_dir: false, .. } => {}
            CatalogPageEvent::Reveal(path) => {
                self.pages.catalog = None;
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
            CatalogPageEvent::Close => {
                if let Some(page) = self.pages.catalog.take() {
                    self.dismiss_page(&page.owner, window, cx);
                }
            }
        }
    }

    /// Renders the active Catalog page if owned by the current tab.
    pub(super) fn render_catalog_page(&self) -> Option<AnyElement> {
        let page = self
            .pages
            .catalog
            .as_ref()
            .filter(|p| self.shows(&p.owner))?;
        Some(page.view.clone().into_any_element())
    }
}
