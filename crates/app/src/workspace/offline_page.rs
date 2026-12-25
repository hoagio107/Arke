// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Offline drive & removable media browser page (`arke_catalog::offline`).
//!
//! Lets users browse folder trees and search files inside previously snapshotted USB drives,
//! external HDDs, or network shares even while disconnected, using a virtualized [`uniform_list`]
//! backed by cached `Arc<[OfflineEntry]>` slices and the shared snapshot cache.

use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use arke_catalog::offline::{
    OfflineEntry, OfflineSnapshot, OfflineVolume, VolumeId, capture_snapshot, list_dir,
    load_snapshot, make_volume_id, save_snapshot, search_snapshot,
};
use arke_core::filetype::kind_for_name;
use arke_core::format::format_size;
use arke_core::index_query::Query;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable, KeyDownEvent,
    MouseButton, MouseDownEvent, Render, Subscription, Task, UniformListScrollHandle, Window, div,
    prelude::*, uniform_list,
};
use rust_i18n::t;

use super::Workspace;
use crate::assets::Icon;
use crate::catalog_store::{CatalogStore, load_offline_snapshot_cached};
use crate::components::{IconButton, IconButtonSize, field};
use crate::explorer::{Services, kind_icon, spawn_thread};
use crate::redraw::Stores;
use crate::scrollbar::ScrollbarDrag;
use crate::text_input::{InputEvent, TextInput};
use crate::theme;

/// Events sent from [`OfflineView`] to [`Workspace`].
pub(super) enum OfflinePageEvent {
    /// Close the offline drive browser page.
    Close,
}

/// GPUI entity browsing one saved [`OfflineSnapshot`].
pub(super) struct OfflineView {
    volume_id: VolumeId,
    services: Services,
    focus: FocusHandle,
    search: Entity<TextInput>,
    scroll: UniformListScrollHandle,
    scrollbar_drag: ScrollbarDrag,
    snapshot: Option<Arc<OfflineSnapshot>>,
    rel_dir: String,
    searching: bool,
    visible: Arc<[OfflineEntry]>,
    notice: Option<String>,
    load_task: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl gpui::EventEmitter<OfflinePageEvent> for OfflineView {}

impl Focusable for OfflineView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl OfflineView {
    fn new(
        volume_id: VolumeId,
        services: Services,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let placeholder = t!("catalog.filter_placeholder").into_owned();
        let search = cx.new(|cx| TextInput::new(placeholder, cx).key_stop());
        let mut subs = crate::redraw::follow(Stores::CATALOG | Stores::SETTINGS, cx);
        subs.push(
            cx.subscribe_in(&search, window, |this, _, event, window, cx| match event {
                InputEvent::Changed | InputEvent::Confirm => {
                    this.rebuild_visible(cx);
                    cx.notify();
                }
                InputEvent::Cancel => {
                    this.handle_escape(window, cx);
                }
            }),
        );
        let mut view = Self {
            volume_id,
            services,
            focus,
            search,
            scroll: UniformListScrollHandle::new(),
            scrollbar_drag: ScrollbarDrag::default(),
            snapshot: None,
            rel_dir: String::new(),
            searching: false,
            visible: Arc::from([]),
            notice: None,
            load_task: None,
            _subs: subs,
        };
        view.load_bg(cx);
        view
    }

    fn handle_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search.read(cx).committed_text().is_empty() {
            cx.emit(OfflinePageEvent::Close);
        } else {
            self.search
                .update(cx, |inp, cx| inp.set_text(String::new(), cx));
            self.rebuild_visible(cx);
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    /// Recomputes `visible` only when the snapshot, current relative folder, or search query
    /// changes — never inside `render()`.
    fn rebuild_visible(&mut self, cx: &App) {
        let q_text = self.search.read(cx).committed_text();
        self.searching = !q_text.trim().is_empty();
        let Some(snap) = &self.snapshot else {
            self.visible = Arc::from([]);
            return;
        };
        let list: Vec<OfflineEntry> = if self.searching {
            let parsed = Query::parse(&q_text, crate::platform::sys::clock());
            search_snapshot(snap, &parsed, 500)
                .into_iter()
                .cloned()
                .collect()
        } else {
            list_dir(snap, &self.rel_dir).into_iter().cloned().collect()
        };
        self.visible = Arc::from(list);
    }

    fn load_bg(&mut self, cx: &mut Context<Self>) {
        let Some((dir, cache, vol)) = CatalogStore::try_global(cx).and_then(|s| {
            let s = s.read(cx);
            let dir = s.offline_dir()?.to_path_buf();
            let cache = s.offline_cache();
            let vol = s
                .offline_volumes()
                .iter()
                .find(|v| v.id == self.volume_id)
                .cloned();
            Some((dir, cache, vol))
        }) else {
            return;
        };
        let id = self.volume_id.clone();
        let (tx, rx) = flume::bounded::<Option<Arc<OfflineSnapshot>>>(1);
        spawn_thread("offline-load", move || {
            let loaded = match vol {
                Some(v) => load_offline_snapshot_cached(&cache, &dir, &v).ok(),
                None => load_snapshot(&dir, &id).ok().map(Arc::new),
            };
            let _ = tx.send(loaded);
        });
        self.load_task = Some(cx.spawn(async move |this, cx| {
            let Ok(Some(snap)) = rx.recv_async().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.snapshot = Some(snap);
                this.rebuild_visible(cx);
                cx.notify();
            });
        }));
    }

    fn go_up(&mut self, cx: &mut Context<Self>) {
        if let Some((parent, _)) = self.rel_dir.rsplit_once('/') {
            self.rel_dir = parent.to_owned();
        } else {
            self.rel_dir.clear();
        }
        self.notice = None;
        self.rebuild_visible(cx);
        cx.notify();
    }

    fn activate_entry(&mut self, entry: &OfflineEntry, cx: &mut Context<Self>) {
        if entry.is_dir {
            self.rel_dir.clone_from(&entry.rel_path);
            self.notice = None;
            self.rebuild_visible(cx);
            cx.notify();
            return;
        }
        let Some(snap) = &self.snapshot else {
            return;
        };
        let full = snap
            .volume
            .root_hint
            .join(entry.rel_path.replace('/', std::path::MAIN_SEPARATOR_STR));
        let label = snap.volume.display_name();
        let shell = Arc::clone(&self.services.shell);
        let (tx, rx) = flume::bounded::<Option<String>>(1);
        spawn_thread("offline-open", move || {
            if full.exists() {
                let _ = shell.open(&full, None);
                let _ = tx.send(None);
            } else {
                let _ = tx.send(Some(
                    t!("offline.reconnect_notice", name = label.as_str()).into_owned(),
                ));
            }
        });
        cx.spawn(async move |this, cx| {
            if let Ok(msg) = rx.recv_async().await {
                let _ = this.update(cx, |this, cx| {
                    this.notice = msg;
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

impl OfflineView {
    fn render_header(
        &self,
        title: String,
        rel_display: String,
        can_up: bool,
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
                        IconButton::new("offline-up", Icon::ArrowUp, t!("nav.up"))
                            .size(IconButtonSize::Medium)
                            .disabled(!can_up)
                            .key_stop()
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.go_up(cx);
                            })),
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
                                            .px(theme::s_6())
                                            .py(theme::s_2())
                                            .rounded(theme::R_FULL)
                                            .bg(theme::wash_strong())
                                            .text_size(theme::fs_11())
                                            .text_color(theme::text_muted())
                                            .child(t!("offline.badge").into_owned()),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(theme::fs_12())
                                    .text_color(theme::text_subtle())
                                    .truncate()
                                    .child(rel_display),
                            ),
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
                            .w(theme::scaled_px(240.))
                            .child(field(&self.search, window, cx)),
                    )
                    .child(
                        IconButton::new("offline-close", Icon::Close, t!("window.close"))
                            .size(IconButtonSize::Medium)
                            .key_stop()
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                cx.emit(OfflinePageEvent::Close);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let row_h = theme::scaled_px(44.);
        let searching = self.searching;
        range
            .filter_map(|ix| self.visible.get(ix).map(|entry| (ix, entry)))
            .map(|(ix, entry)| Self::render_row(ix, entry, searching, row_h, cx))
            .collect()
    }

    fn render_row(
        ix: usize,
        entry: &OfflineEntry,
        searching: bool,
        row_h: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use crate::a11y::A11yExt as _;
        let name = entry.name().to_owned();
        let kind = kind_for_name(&name, entry.is_dir);
        let sub = entry.parent_rel().to_owned();
        let size_str = if entry.is_dir {
            String::new()
        } else {
            format_size(entry.size)
        };
        let show_sub = searching && !sub.is_empty();
        let click_entry = entry.clone();
        div()
            .id(("off-row", ix))
            .a11y(gpui::Role::ListItem, name.clone())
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
                    if ev.click_count >= 2 || click_entry.is_dir {
                        this.activate_entry(&click_entry, cx);
                    }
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
                            .text_color(theme::text())
                            .truncate()
                            .child(name),
                    )
                    .when(show_sub, |d| {
                        d.child(
                            div()
                                .text_size(theme::fs_11())
                                .text_color(theme::text_subtle())
                                .truncate()
                                .child(sub),
                        )
                    }),
            )
            .when(!size_str.is_empty(), |d| {
                d.child(
                    div()
                        .flex_none()
                        .text_size(theme::fs_12())
                        .text_color(theme::text_subtle())
                        .child(size_str),
                )
            })
            .into_any_element()
    }
}

fn render_offline_notice(notice: String) -> AnyElement {
    use crate::a11y::A11yExt as _;
    div()
        .id("offline-notice")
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
        .child(notice)
        .into_any_element()
}

impl Render for OfflineView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, banner) = match &self.snapshot {
            Some(snap) => {
                let name = snap.volume.display_name();
                let banner = t!(
                    "offline.banner",
                    name = name.as_str(),
                    files = snap.volume.file_count
                )
                .into_owned();
                (name, banner)
            }
            None => (t!("offline.drives").into_owned(), String::new()),
        };
        let can_up = !self.rel_dir.is_empty();
        let rel_display = if self.rel_dir.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", self.rel_dir)
        };
        let count = self.visible.len();
        let body: AnyElement = if count == 0 {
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
                "offline-list",
                count,
                cx.processor(|this, range: Range<usize>, _, cx| this.render_rows(range, cx)),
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
            .id("offline-page")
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
            .child(self.render_header(title, rel_display, can_up, window, cx))
            .when(!banner.is_empty(), |d| {
                d.child(
                    div()
                        .flex_none()
                        .px(theme::s_16())
                        .py(theme::s_6())
                        .border_b_1()
                        .border_color(theme::line())
                        .bg(theme::frame())
                        .text_size(theme::fs_12())
                        .text_color(theme::text_muted())
                        .child(banner),
                )
            })
            .when_some(self.notice.clone(), |d, notice| {
                d.child(render_offline_notice(notice))
            })
            .child(body)
    }
}

/// Active Offline Drive browser page held by [`super::pages::Pages`].
pub(super) struct OfflinePage {
    pub(super) view: Entity<OfflineView>,
    pub(super) title: String,
    pub(super) owner: super::pages::Owner,
    _events: Subscription,
}

impl Workspace {
    /// Whether the active tab is showing an Offline Drive page.
    pub(super) fn offline_open(&self) -> bool {
        self.pages
            .offline
            .as_ref()
            .is_some_and(|p| self.shows(&p.owner))
    }

    pub(super) fn offline_focus(&self, cx: &App) -> Option<FocusHandle> {
        self.pages.offline.as_ref().map(|p| p.view.focus_handle(cx))
    }

    /// Opens an offline drive snapshot in the current or a new tab.
    pub(super) fn open_offline_drive(
        &mut self,
        id: VolumeId,
        new_tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if new_tab {
            self.open_page_tab(window, cx);
        } else {
            self.clear_pages_here();
        }
        let title = CatalogStore::try_global(cx)
            .and_then(|s| {
                s.read(cx)
                    .offline_volumes()
                    .iter()
                    .find(|v| v.id == id)
                    .map(OfflineVolume::display_name)
            })
            .unwrap_or_else(|| t!("offline.drives").into_owned());
        let services = self.services.clone();
        let view = cx.new(|cx| OfflineView::new(id, services, window, cx));
        let events = cx.subscribe_in(&view, window, Self::on_offline_page_event);
        let focus = view.focus_handle(cx);
        self.pages.offline = Some(OfflinePage {
            view,
            title,
            owner: self.owner_here(new_tab, cx),
            _events: events,
        });
        window.focus(&focus, cx);
        cx.notify();
    }

    fn on_offline_page_event(
        &mut self,
        _: &Entity<OfflineView>,
        event: &OfflinePageEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            OfflinePageEvent::Close => {
                if let Some(page) = self.pages.offline.take() {
                    self.dismiss_page(&page.owner, window, cx);
                }
            }
        }
    }

    /// Renders the Offline Drive page if owned by the active tab.
    pub(super) fn render_offline_page(&self) -> Option<AnyElement> {
        let page = self
            .pages
            .offline
            .as_ref()
            .filter(|p| self.shows(&p.owner))?;
        Some(page.view.clone().into_any_element())
    }

    /// Captures and saves a compressed offline snapshot of `root` on a background thread.
    pub(super) fn capture_offline_snapshot(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        let store = CatalogStore::global(cx);
        let Some(base_dir) = store
            .read(cx)
            .offline_dir()
            .map(std::path::Path::to_path_buf)
        else {
            return;
        };
        let label = self
            .active_view()
            .read(cx)
            .places
            .iter()
            .find(|p| p.path == root)
            .map_or_else(|| root.display().to_string(), |p| p.label.clone());
        let shell = Arc::clone(&self.services.shell);
        let (tx, rx) = flume::bounded::<Result<OfflineVolume, String>>(1);
        spawn_thread("offline-capture", move || {
            let serial = crate::platform::sys::volume_serial(&root);
            let (free_bytes, total_bytes) = shell
                .disk_spaces(std::slice::from_ref(&root))
                .into_iter()
                .next()
                .map_or((0, 0), |(_, space)| space);
            let vol = OfflineVolume {
                id: make_volume_id(serial, &root),
                label,
                root_hint: root.clone(),
                serial,
                total_bytes,
                free_bytes,
                file_count: 0,
                folder_count: 0,
                captured_at: 0,
                auto_refresh: false,
            };
            let cancel = AtomicBool::new(false);
            let result = capture_snapshot(&root, vol, &cancel, &mut |_| {})
                .and_then(|snap| {
                    save_snapshot(&base_dir, &snap)?;
                    Ok(snap.volume)
                })
                .map_err(|e| e.to_string());
            let _ = tx.send(result);
        });
        let store_weak = store.downgrade();
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.recv_async().await else {
                return;
            };
            let _ = this.update(cx, |ws, cx| match result {
                Ok(vol) => {
                    let msg = t!(
                        "offline.snapshot_saved",
                        name = vol.display_name(),
                        files = vol.file_count
                    )
                    .into_owned();
                    if let Some(store) = store_weak.upgrade() {
                        store.update(cx, |c, cx| c.record_offline_volume(vol, cx));
                    }
                    ws.active_view().update(cx, |e, cx| {
                        e.notice.text = Some(msg);
                        cx.notify();
                    });
                }
                Err(err) => {
                    let msg = t!("offline.snapshot_failed", error = err).into_owned();
                    ws.active_view().update(cx, |e, cx| {
                        e.notice.text = Some(msg);
                        cx.notify();
                    });
                }
            });
        })
        .detach();
    }
}
