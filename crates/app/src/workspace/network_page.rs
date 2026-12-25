// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Local Network browser page (`NetworkView`): shows saved/mapped network shares immediately
//! alongside a live on-demand LAN discovery scan (WS-Discovery + mDNS `_smb._tcp.local.`).
//!
//! Clicking any discovered PC or NAS opens `\\<host>` directly inside Arke's share browser.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use arke_core::lan_discovery::{DiscoverySource, LanHost};
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable, KeyDownEvent, Render,
    ScrollHandle, SharedString, Subscription, Task, Window, div, prelude::*,
};
use rust_i18n::t;

use super::Workspace;
use crate::a11y::A11yExt as _;
use crate::assets::Icon;
use crate::components::{Button, ButtonSize, ButtonVariant, IconButton, IconButtonSize};
use crate::explorer::spawn_thread;
use crate::scrollbar::{ScrollbarState, scrollbar};
use crate::settings::SettingsStore;
use crate::shell::{Place, PlaceKind};
use crate::theme;

/// How long one LAN scan listens for WS-Discovery / mDNS replies.
const SCAN_TIMEOUT: Duration = Duration::from_millis(2200);

pub(super) enum NetworkPageEvent {
    /// Navigate the active explorer pane to `path` (`\\host` or mapped network drive).
    Open(PathBuf),
    /// Open Arke's "Connect to server / Map network drive" dialog.
    ConnectServer,
    /// Close the Network page.
    Close,
}

/// GPUI entity rendering the Network Neighborhood & LAN Discovery page.
pub(super) struct NetworkView {
    focus: FocusHandle,
    places: Arc<[Place]>,
    saved: Vec<(String, PathBuf)>,
    discovered: Vec<LanHost>,
    scanning: bool,
    serial: u64,
    cancel: Arc<AtomicBool>,
    scan_task: Option<Task<()>>,
    scroll: ScrollHandle,
    scrollbar_state: std::rc::Rc<ScrollbarState>,
    _settings_sub: Option<Subscription>,
}

impl gpui::EventEmitter<NetworkPageEvent> for NetworkView {}

impl Focusable for NetworkView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Drop for NetworkView {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl NetworkView {
    fn new(places: Arc<[Place]>, cx: &mut Context<Self>) -> Self {
        let saved = collect_saved_network(&places, cx);
        let settings_sub = SettingsStore::try_global(cx).map(|store| {
            cx.observe(&store, |this, _, cx| {
                this.saved = collect_saved_network(&this.places, cx);
                cx.notify();
            })
        });
        let mut view = Self {
            focus: cx.focus_handle(),
            places,
            saved,
            discovered: Vec::new(),
            scanning: false,
            serial: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            scan_task: None,
            scroll: ScrollHandle::new(),
            scrollbar_state: std::rc::Rc::default(),
            _settings_sub: settings_sub,
        };
        view.start_scan(cx);
        view
    }

    fn start_scan(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Arc::clone(&cancel);
        self.serial += 1;
        let serial = self.serial;
        self.scanning = true;
        let (tx, rx) = flume::bounded::<Vec<LanHost>>(1);
        spawn_thread("lan-discovery", move || {
            let hosts = arke_core::lan_discovery::discover(SCAN_TIMEOUT, &cancel);
            let _ = tx.send(hosts);
        });
        self.scan_task = Some(cx.spawn(async move |this, cx| {
            let hosts = rx.recv_async().await.ok();
            let _ = this.update(cx, |this, cx| {
                if this.serial != serial {
                    return;
                }
                if let Some(hosts) = hosts {
                    this.discovered = hosts;
                }
                this.scanning = false;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex_none()
            .px(theme::s_16())
            .py(theme::s_12())
            .border_b_1()
            .border_color(theme::line())
            .flex()
            .items_center()
            .justify_between()
            .gap(theme::s_12())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_12())
                    .child(crate::assets::tinted(
                        Icon::Globe,
                        theme::scaled_px(22.),
                        theme::text_muted(),
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(theme::fs_15())
                                    .font_weight(theme::FW_STRONG)
                                    .text_color(theme::text())
                                    .child(t!("network_page.title").into_owned()),
                            )
                            .child(
                                div()
                                    .text_size(theme::fs_12())
                                    .text_color(theme::text_subtle())
                                    .child(if self.scanning {
                                        t!("network_page.scanning").into_owned()
                                    } else {
                                        t!(
                                            "network_page.found_count",
                                            count = self.discovered.len()
                                        )
                                        .into_owned()
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_8())
                    .child(
                        Button::new("net-connect", t!("network_page.connect").into_owned())
                            .size(ButtonSize::Small)
                            .variant(ButtonVariant::Quiet)
                            .key_stop()
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                cx.emit(NetworkPageEvent::ConnectServer);
                            })),
                    )
                    .child(
                        Button::new("net-rescan", t!("network_page.rescan").into_owned())
                            .size(ButtonSize::Small)
                            .variant(ButtonVariant::Primary)
                            .disabled(self.scanning)
                            .key_stop()
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.start_scan(cx);
                            })),
                    )
                    .child(
                        IconButton::new("net-close", Icon::Close, t!("window.close").into_owned())
                            .size(IconButtonSize::Small)
                            .key_stop()
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                cx.emit(NetworkPageEvent::Close);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_saved(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.saved.is_empty() {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_col()
                .gap(theme::s_6())
                .child(
                    div()
                        .text_size(theme::fs_12())
                        .font_weight(theme::FW_STRONG)
                        .text_color(theme::text_subtle())
                        .child(t!("network_page.saved_heading").into_owned()),
                )
                .child(div().flex().flex_wrap().gap(theme::s_8()).children(
                    self.saved.iter().enumerate().map(|(ix, (label, path))| {
                        let target = path.clone();
                        let path_str = path.display().to_string();
                        let a11y_label = format!("{label}, {path_str}");
                        div()
                            .id(("net-saved", ix))
                            .a11y_button(a11y_label)
                            .w(theme::scaled_px(240.))
                            .p(theme::s_12())
                            .rounded(theme::r_8())
                            .bg(theme::surface())
                            .border_1()
                            .border_color(theme::line())
                            .hover(|s| s.bg(theme::wash()))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap(theme::s_12())
                            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                cx.emit(NetworkPageEvent::Open(target.clone()));
                            }))
                            .child(crate::assets::tinted(
                                Icon::NetDrive,
                                theme::scaled_px(20.),
                                theme::text_muted(),
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_size(theme::fs_13())
                                            .text_color(theme::text())
                                            .truncate()
                                            .child(SharedString::from(label.clone())),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme::fs_11())
                                            .text_color(theme::text_subtle())
                                            .truncate()
                                            .child(path_str),
                                    ),
                            )
                    }),
                ))
                .into_any_element(),
        )
    }

    fn render_discovered(&self, cx: &mut Context<Self>) -> AnyElement {
        let content: AnyElement = if self.discovered.is_empty() {
            div()
                .p(theme::s_16())
                .rounded(theme::r_8())
                .bg(theme::frame())
                .border_1()
                .border_color(theme::line())
                .text_size(theme::fs_13())
                .text_color(theme::text_subtle())
                .child(if self.scanning {
                    t!("network_page.scanning").into_owned()
                } else {
                    t!("network_page.none_found").into_owned()
                })
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_wrap()
                .gap(theme::s_8())
                .children(self.discovered.iter().enumerate().map(|(ix, host)| {
                    let target = host.smb_path();
                    let badge = match host.source {
                        DiscoverySource::WsDiscovery => "WS-Discovery",
                        DiscoverySource::Mdns => "mDNS",
                    };
                    let subtitle = format!("{}  ·  {badge}", host.address);
                    let a11y_label = format!("{}, {}", host.name, host.address);
                    div()
                        .id(("net-host", ix))
                        .a11y_button(a11y_label)
                        .w(theme::scaled_px(240.))
                        .p(theme::s_12())
                        .rounded(theme::r_8())
                        .bg(theme::surface())
                        .border_1()
                        .border_color(theme::line())
                        .hover(|s| s.bg(theme::wash()))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(theme::s_12())
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            cx.emit(NetworkPageEvent::Open(target.clone()));
                        }))
                        .child(crate::assets::tinted(
                            Icon::Drive,
                            theme::scaled_px(20.),
                            theme::text_muted(),
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(theme::fs_13())
                                        .text_color(theme::text())
                                        .truncate()
                                        .child(SharedString::from(host.name.clone())),
                                )
                                .child(
                                    div()
                                        .text_size(theme::fs_11())
                                        .text_color(theme::text_subtle())
                                        .truncate()
                                        .child(subtitle),
                                ),
                        )
                }))
                .into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .gap(theme::s_6())
            .child(
                div()
                    .text_size(theme::fs_12())
                    .font_weight(theme::FW_STRONG)
                    .text_color(theme::text_subtle())
                    .child(t!("network_page.discovered_heading").into_owned()),
            )
            .child(content)
            .into_any_element()
    }
}

impl Render for NetworkView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("network-page")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|_, e: &KeyDownEvent, _, cx| {
                if e.keystroke.key == "escape" {
                    cx.stop_propagation();
                    cx.emit(NetworkPageEvent::Close);
                }
            }))
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::paper())
            .child(self.render_header(cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("network-scroll")
                            .track_scroll(&self.scroll)
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p(theme::s_16())
                            .flex()
                            .flex_col()
                            .gap(theme::s_16())
                            .children(self.render_saved(cx))
                            .child(self.render_discovered(cx)),
                    )
                    .child(scrollbar(
                        self.scroll.clone(),
                        std::rc::Rc::clone(&self.scrollbar_state),
                    )),
            )
    }
}

fn collect_saved_network(places: &[Place], cx: &App) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for place in places {
        if matches!(place.kind, PlaceKind::Drive { remote: true, .. }) {
            out.push((place.label.clone(), place.path.clone()));
        }
    }
    if let Some(store) = SettingsStore::try_global(cx) {
        let state = store.read(cx).state.get();
        for share in &state.net_places {
            if !out
                .iter()
                .any(|(_, existing)| arke_core::path::same(existing, share))
            {
                let label = crate::place_names::share_label(share);
                out.push((label, share.clone()));
            }
        }
    }
    out
}

/// Active Network page held by [`super::pages::Pages`].
pub(super) struct NetworkPage {
    pub(super) view: Entity<NetworkView>,
    pub(super) owner: super::pages::Owner,
    _events: Subscription,
}

impl Workspace {
    pub(super) fn network_open(&self) -> bool {
        self.pages
            .network
            .as_ref()
            .is_some_and(|p| self.shows(&p.owner))
    }

    pub(super) fn network_focus(&self, cx: &App) -> Option<FocusHandle> {
        self.pages.network.as_ref().map(|p| p.view.focus_handle(cx))
    }

    /// Opens the LAN Network Neighborhood browser page in the current or a new tab.
    pub(super) fn open_network_page(
        &mut self,
        new_tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if new_tab {
            self.open_page_tab(window, cx);
        } else {
            self.clear_pages_here();
        }
        let places: Arc<[Place]> = Arc::clone(&self.active_view().read(cx).places);
        let view = cx.new(|cx| NetworkView::new(places, cx));
        let events = cx.subscribe_in(&view, window, Self::on_network_page_event);
        let focus = view.focus_handle(cx);
        self.pages.network = Some(NetworkPage {
            view,
            owner: self.owner_here(new_tab, cx),
            _events: events,
        });
        window.focus(&focus, cx);
        cx.notify();
    }

    fn on_network_page_event(
        &mut self,
        _: &Entity<NetworkView>,
        event: &NetworkPageEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            NetworkPageEvent::Open(path) => {
                self.pages.network = None;
                let view = self.active_view().clone();
                view.update(cx, |e, cx| {
                    e.navigate(path.clone(), arke_core::NavKind::New, cx);
                });
                self.focus_active(window, cx);
                cx.notify();
            }
            NetworkPageEvent::ConnectServer => {
                self.open_map_drive(window, cx);
            }
            NetworkPageEvent::Close => {
                if let Some(page) = self.pages.network.take() {
                    self.dismiss_page(&page.owner, window, cx);
                }
            }
        }
    }

    /// Renders the active Network page if owned by the active tab.
    pub(super) fn render_network_page(&self) -> Option<AnyElement> {
        let page = self
            .pages
            .network
            .as_ref()
            .filter(|p| self.shows(&p.owner))?;
        Some(page.view.clone().into_any_element())
    }
}
