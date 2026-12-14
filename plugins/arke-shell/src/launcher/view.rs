//! Windows 11 & Arke-styled App Launcher popup:
//! - True alpha-transparent outer frame with Arke's `theme::elev_menu()` soft drop shadow (zero
//!   white triangular corners, zero DWM double-border glitch).
//! - Clean neutral search bar (`theme::line_strong()`, never alarm-red) with instant `nucleo`
//!   fuzzy filtering.
//! - Real Windows 11 / RustyFiles "Pinned" 5-column grid (using the user's real taskbar pinned
//!   apps with crisp arrow-free resolved `.exe` icons and NO forced pre-selected tile #0 box) plus
//!   an "All apps ›" toggle to browse all installed Start Menu apps cleanly.
//! - Footer bar with Arke Files (`PlaceArt::Home`), Lock (`Icon::Lock`), and Power (`Icon::Power`)
//!   with inline confirmation for Restart / Shut down.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use arke_ui::a11y::A11yExt as _;
use arke_ui::assets::Icon;
use arke_ui::components::{Button, ButtonSize, ButtonVariant};
use arke_ui::keynav::KeyStop as _;
use arke_ui::place_art::PlaceArt;
use arke_ui::theme::{self, UiFont as _};
use gpui::{
    AnyElement, ClickEvent, Context, FocusHandle, Focusable, KeyDownEvent, ObjectFit, RenderImage,
    Role, SharedString, Window, div, img, prelude::*, px,
};
use image::RgbaImage;

use crate::art;
use crate::config::PinnedApp;
use crate::launcher::index::{AppEntry, fuzzy_rank, scan_installed_apps};
use crate::launcher::launch::{
    PowerAction, launch_arke_files, launch_target_async, run_power_action_async,
};
use crate::taskbar::windows::{load_crisp_icon_bitmap, primary_monitor_scale};

const MAX_PINNED_TILES: usize = 15;
const MAX_SEARCH_RESULTS: usize = 10;
const MAX_ALL_APPS_ROWS: usize = 12;

/// Outer transparent margin holding Arke's `theme::elev_menu()` shadow cleanly without clipping.
pub(crate) const LAUNCHER_SHADOW_PAD: f32 = 18.0;

/// Callback invoked when the App Launcher popup closes.
pub(crate) type CloseCallback = Arc<dyn Fn(&mut Window, &mut gpui::App)>;

/// Interactive App Launcher popup view anchored above the bottom taskbar.
pub(crate) struct LauncherView {
    focus: FocusHandle,
    pinned: Vec<PinnedApp>,
    apps: Arc<Vec<AppEntry>>,
    icons: HashMap<String, Arc<RenderImage>>,
    loading: bool,
    show_all_apps: bool,
    all_apps_offset: usize,
    query: String,
    filtered: Vec<usize>,
    /// Selected search result index (only highlighted while searching or navigating by keyboard).
    selected: Option<usize>,
    show_power_menu: bool,
    pending_power_confirm: Option<PowerAction>,
    on_close: CloseCallback,
}

impl LauncherView {
    /// Creates a new [`LauncherView`] and triggers Start Menu + icon indexing off the UI thread.
    pub(crate) fn new(
        pinned: Vec<PinnedApp>,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_close: CloseCallback,
    ) -> Self {
        let close_blur = Arc::clone(&on_close);
        cx.observe_window_activation(window, move |this, window, cx| {
            if !window.is_window_active() {
                this.release_icons(cx);
                let close = Arc::clone(&close_blur);
                cx.defer_in(window, move |_, window, cx| {
                    (close)(window, cx);
                });
            }
        })
        .detach();

        let pinned_for_scan = pinned.clone();
        let view = Self {
            focus: cx.focus_handle(),
            pinned,
            apps: Arc::new(Vec::new()),
            icons: HashMap::new(),
            loading: true,
            show_all_apps: false,
            all_apps_offset: 0,
            query: String::new(),
            filtered: Vec::new(),
            selected: None,
            show_power_menu: false,
            pending_power_confirm: None,
            on_close,
        };

        let (tx, rx) = flume::bounded(1);
        arke_platform::spawn_thread("shell-launcher-scan", move || {
            let dpi = primary_monitor_scale();
            let mut preloaded = Vec::new();
            // 1. Load crisp Lanczos3 1:1 physical-pixel icons (36 logical px) for Pinned apps FIRST.
            for pin in pinned_for_scan.iter().take(MAX_PINNED_TILES) {
                if pin.target.is_empty() {
                    continue;
                }
                let p_path = Path::new(&pin.target);
                #[cfg(windows)]
                let bmp = if p_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
                {
                    crate::taskbar::pins::resolve_lnk_target(p_path)
                        .and_then(|res| load_crisp_icon_bitmap(&res, 36.0, dpi))
                        .or_else(|| load_crisp_icon_bitmap(p_path, 36.0, dpi))
                } else {
                    load_crisp_icon_bitmap(p_path, 36.0, dpi)
                };
                #[cfg(not(windows))]
                let bmp = load_crisp_icon_bitmap(p_path, 36.0, dpi);
                if let Some(bmp) = bmp {
                    preloaded.push((pin.id.clone(), bmp.width, bmp.height, bmp.rgba));
                }
            }
            // 2. Scan Start Menu apps and preload resolved-`.exe` (arrow-free) 24px icons.
            let scanned = scan_installed_apps();
            for app in scanned.iter().take(48) {
                if app.is_aumid {
                    continue;
                }
                let icon_src = if app.icon_path.is_empty() {
                    &app.target
                } else {
                    &app.icon_path
                };
                let bmp = load_crisp_icon_bitmap(Path::new(icon_src), 24.0, dpi)
                    .or_else(|| load_crisp_icon_bitmap(Path::new(&app.target), 24.0, dpi));
                if let Some(bmp) = bmp {
                    preloaded.push((app.id.clone(), bmp.width, bmp.height, bmp.rgba));
                }
            }
            let _ = tx.send((scanned, preloaded));
        });
        cx.spawn(async move |this, cx| {
            if let Ok((scanned, preloaded)) = rx.recv_async().await {
                let _ = this.update(cx, |this, cx| {
                    this.apps = Arc::new(scanned);
                    this.loading = false;
                    for (id, w, h, mut rgba) in preloaded {
                        for p in rgba.as_chunks_mut::<4>().0 {
                            p.swap(0, 2);
                        }
                        if let Some(buf) = RgbaImage::from_raw(w, h, rgba) {
                            let img_arc = Arc::new(RenderImage::new(vec![image::Frame::new(buf)]));
                            if let Some(old) = this.icons.insert(id, img_arc) {
                                cx.defer(move |cx| cx.drop_image(old, None));
                            }
                        }
                    }
                    this.recompute_filter();
                    cx.notify();
                });
            }
        })
        .detach();
        view
    }

    fn release_icons(&mut self, cx: &mut Context<Self>) {
        let old: Vec<Arc<RenderImage>> = self.icons.drain().map(|(_, v)| v).collect();
        if !old.is_empty() {
            cx.defer(move |cx| {
                for img_arc in old {
                    cx.drop_image(img_arc, None);
                }
            });
        }
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.release_icons(cx);
        (self.on_close)(window, cx);
    }

    fn recompute_filter(&mut self) {
        if self.query.trim().is_empty() {
            self.filtered.clear();
            self.selected = None;
        } else {
            self.filtered = fuzzy_rank(&self.apps, &self.query, MAX_SEARCH_RESULTS);
            self.selected = (!self.filtered.is_empty()).then_some(0);
        }
    }

    fn launch_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.query.trim().is_empty() {
            let sel = self.selected.unwrap_or(0);
            if let Some(&idx) = self.filtered.get(sel)
                && let Some(entry) = self.apps.get(idx)
            {
                launch_target_async(entry.target.clone(), String::new(), entry.is_aumid);
                self.close(window, cx);
            }
        } else if let Some(sel) = self.selected
            && !self.show_all_apps
            && let Some(pin) = self.pinned.get(sel)
        {
            launch_target_async(pin.target.clone(), pin.args.clone(), false);
            self.close(window, cx);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        match key {
            "escape" => {
                if self.pending_power_confirm.is_some() {
                    self.pending_power_confirm = None;
                    cx.notify();
                } else if self.show_power_menu {
                    self.show_power_menu = false;
                    cx.notify();
                } else if !self.query.is_empty() {
                    self.query.clear();
                    self.recompute_filter();
                    cx.notify();
                } else if self.show_all_apps {
                    self.show_all_apps = false;
                    cx.notify();
                } else {
                    self.close(window, cx);
                }
            }
            "enter" => self.launch_selected(window, cx),
            "down" => {
                if !self.query.trim().is_empty() && !self.filtered.is_empty() {
                    let cur = self.selected.unwrap_or(0);
                    self.selected = Some((cur + 1).min(self.filtered.len().saturating_sub(1)));
                    cx.notify();
                } else if self.show_all_apps {
                    let max_off = self.apps.len().saturating_sub(MAX_ALL_APPS_ROWS);
                    self.all_apps_offset = (self.all_apps_offset + 1).min(max_off);
                    cx.notify();
                } else if !self.pinned.is_empty() {
                    let max = self.pinned.len().min(MAX_PINNED_TILES).saturating_sub(1);
                    let next = self.selected.map_or(0, |s| (s + 5).min(max));
                    self.selected = Some(next);
                    cx.notify();
                }
            }
            "up" => {
                if !self.query.trim().is_empty() && !self.filtered.is_empty() {
                    let cur = self.selected.unwrap_or(0);
                    self.selected = Some(cur.saturating_sub(1));
                    cx.notify();
                } else if self.show_all_apps {
                    self.all_apps_offset = self.all_apps_offset.saturating_sub(1);
                    cx.notify();
                } else if let Some(s) = self.selected {
                    self.selected = Some(s.saturating_sub(5));
                    cx.notify();
                }
            }
            "right" if self.query.trim().is_empty() && !self.show_all_apps => {
                if !self.pinned.is_empty() {
                    let max = self.pinned.len().min(MAX_PINNED_TILES).saturating_sub(1);
                    self.selected = Some(self.selected.map_or(0, |s| (s + 1).min(max)));
                    cx.notify();
                }
            }
            "left" if self.query.trim().is_empty() && !self.show_all_apps => {
                if let Some(s) = self.selected {
                    self.selected = Some(s.saturating_sub(1));
                    cx.notify();
                }
            }
            "backspace" => {
                if !self.query.is_empty() {
                    self.query.pop();
                    self.recompute_filter();
                    cx.notify();
                }
            }
            _ => {
                if !event.keystroke.modifiers.control
                    && !event.keystroke.modifiers.alt
                    && let Some(ref ch) = event.keystroke.key_char
                    && !ch.chars().any(char::is_control)
                    && self.query.len() < 120
                {
                    self.query.push_str(ch);
                    self.recompute_filter();
                    cx.notify();
                }
            }
        }
    }

    fn icon_for_key(&self, key: &str, name: &str, side: f32) -> AnyElement {
        if let Some(img_arc) = self.icons.get(key) {
            img(Arc::clone(img_arc))
                .size(px(side))
                .object_fit(ObjectFit::Contain)
                .into_any_element()
        } else if name.eq_ignore_ascii_case("Arke") || name.eq_ignore_ascii_case("Arke Files") {
            art::place_icon(PlaceArt::Home, px(side))
        } else {
            art::ui_icon(
                Icon::WindowStart,
                px((side - 4.0).max(16.0)),
                theme::text_muted(),
            )
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "renders the Pinned 5-column Start grid with header and All apps button"
    )]
    fn render_pinned_grid(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut tiles: Vec<AnyElement> = Vec::new();
        for (pos, pin) in self.pinned.iter().take(MAX_PINNED_TILES).enumerate() {
            let is_sel = self.selected == Some(pos);
            let target = pin.target.clone();
            let args = pin.args.clone();
            let label = pin.name.clone();
            let icon = self.icon_for_key(&pin.id, &pin.name, 36.0);
            tiles.push(
                div()
                    .id(SharedString::from(format!("launcher-tile-{pos}")))
                    .key_stop()
                    .a11y(Role::Button, label.clone())
                    .cursor_pointer()
                    .w(px(94.0))
                    .h(px(84.0))
                    .px(theme::s_6())
                    .py(theme::s_8())
                    .rounded(theme::r_8())
                    .bg(if is_sel {
                        theme::card()
                    } else {
                        theme::clear()
                    })
                    .border_1()
                    .border_color(if is_sel {
                        theme::line()
                    } else {
                        theme::clear()
                    })
                    .hover(|s| s.bg(theme::wash()))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(theme::s_6())
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        launch_target_async(target.clone(), args.clone(), false);
                        this.close(window, cx);
                    }))
                    .child(icon)
                    .child(
                        div()
                            .w_full()
                            .text_size(theme::fs_11())
                            .text_color(theme::text())
                            .text_center()
                            .truncate()
                            .child(label),
                    )
                    .into_any_element(),
            );
        }

        div()
            .flex_1()
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(theme::s_4())
                    .child(
                        div()
                            .text_size(theme::fs_13())
                            .font_weight(theme::FW_STRONG)
                            .text_color(theme::text())
                            .child("Pinned"),
                    )
                    .child(
                        div()
                            .id("launcher-all-apps-btn")
                            .key_stop()
                            .a11y(Role::Button, "Show all installed apps")
                            .cursor_pointer()
                            .h(px(26.0))
                            .px(theme::s_8())
                            .rounded(theme::r_4())
                            .bg(theme::card())
                            .border_1()
                            .border_color(theme::line())
                            .hover(|s| s.bg(theme::wash()))
                            .flex()
                            .items_center()
                            .gap(theme::s_4())
                            .text_size(theme::fs_11())
                            .text_color(theme::text())
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.show_all_apps = true;
                                this.all_apps_offset = 0;
                                this.selected = None;
                                cx.notify();
                            }))
                            .child(format!("All apps ({})", self.apps.len()))
                            .child(art::ui_icon(
                                Icon::ChevronRight,
                                px(12.0),
                                theme::text_muted(),
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .content_start()
                    .gap(theme::s_8())
                    .children(tiles),
            )
            .into_any_element()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "renders the paged All apps list with Back button and pagination controls"
    )]
    fn render_all_apps_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let total = self.apps.len();
        let slice = self
            .apps
            .iter()
            .skip(self.all_apps_offset)
            .take(MAX_ALL_APPS_ROWS);
        let rows: Vec<AnyElement> = slice
            .enumerate()
            .map(|(pos, entry)| {
                let target = entry.target.clone();
                let is_aumid = entry.is_aumid;
                let icon = self.icon_for_key(&entry.id, &entry.name, 22.0);
                div()
                    .id(SharedString::from(format!("launcher-all-{pos}")))
                    .key_stop()
                    .a11y(Role::Button, entry.name.clone())
                    .cursor_pointer()
                    .h(px(32.0))
                    .px(theme::s_8())
                    .rounded(theme::r_8())
                    .hover(|s| s.bg(theme::wash()))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme::s_8())
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        launch_target_async(target.clone(), String::new(), is_aumid);
                        this.close(window, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::s_8())
                            .min_w_0()
                            .child(icon)
                            .child(
                                div()
                                    .text_size(theme::fs_13())
                                    .text_color(theme::text())
                                    .truncate()
                                    .child(entry.name.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme::fs_11())
                            .text_color(theme::text_subtle())
                            .child(entry.category.clone()),
                    )
                    .into_any_element()
            })
            .collect();

        let can_prev = self.all_apps_offset > 0;
        let can_next = self.all_apps_offset + MAX_ALL_APPS_ROWS < total;

        div()
            .flex_1()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(theme::s_4())
                    .child(
                        div()
                            .text_size(theme::fs_13())
                            .font_weight(theme::FW_STRONG)
                            .text_color(theme::text())
                            .child(format!("All apps ({total})")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::s_4())
                            .when(can_prev, |el| {
                                el.child(
                                    div()
                                        .id("launcher-all-prev")
                                        .key_stop()
                                        .a11y(Role::Button, "Previous apps page")
                                        .cursor_pointer()
                                        .size(px(26.0))
                                        .rounded(theme::r_4())
                                        .bg(theme::card())
                                        .border_1()
                                        .border_color(theme::line())
                                        .hover(|s| s.bg(theme::wash()))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                            this.all_apps_offset = this
                                                .all_apps_offset
                                                .saturating_sub(MAX_ALL_APPS_ROWS);
                                            cx.notify();
                                        }))
                                        .child(art::ui_icon(
                                            Icon::ArrowLeft,
                                            px(12.0),
                                            theme::text_muted(),
                                        )),
                                )
                            })
                            .when(can_next, |el| {
                                el.child(
                                    div()
                                        .id("launcher-all-next")
                                        .key_stop()
                                        .a11y(Role::Button, "Next apps page")
                                        .cursor_pointer()
                                        .size(px(26.0))
                                        .rounded(theme::r_4())
                                        .bg(theme::card())
                                        .border_1()
                                        .border_color(theme::line())
                                        .hover(|s| s.bg(theme::wash()))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                            let max_off =
                                                this.apps.len().saturating_sub(MAX_ALL_APPS_ROWS);
                                            this.all_apps_offset = (this.all_apps_offset
                                                + MAX_ALL_APPS_ROWS)
                                                .min(max_off);
                                            cx.notify();
                                        }))
                                        .child(art::ui_icon(
                                            Icon::ArrowRight,
                                            px(12.0),
                                            theme::text_muted(),
                                        )),
                                )
                            })
                            .child(
                                div()
                                    .id("launcher-back-pinned")
                                    .key_stop()
                                    .a11y(Role::Button, "Back to Pinned apps")
                                    .cursor_pointer()
                                    .h(px(26.0))
                                    .px(theme::s_8())
                                    .rounded(theme::r_4())
                                    .bg(theme::card())
                                    .border_1()
                                    .border_color(theme::line())
                                    .hover(|s| s.bg(theme::wash()))
                                    .flex()
                                    .items_center()
                                    .gap(theme::s_4())
                                    .text_size(theme::fs_11())
                                    .text_color(theme::text())
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.show_all_apps = false;
                                        cx.notify();
                                    }))
                                    .child(art::ui_icon(
                                        Icon::ArrowLeft,
                                        px(12.0),
                                        theme::text_muted(),
                                    ))
                                    .child("Back"),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .overflow_hidden()
                    .children(rows),
            )
            .into_any_element()
    }

    fn render_search_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut rows: Vec<AnyElement> = Vec::new();
        for (pos, &app_idx) in self.filtered.iter().enumerate() {
            let Some(entry) = self.apps.get(app_idx) else {
                continue;
            };
            let is_sel = self.selected == Some(pos);
            let target = entry.target.clone();
            let is_aumid = entry.is_aumid;
            let icon = self.icon_for_key(&entry.id, &entry.name, 24.0);
            rows.push(
                div()
                    .id(SharedString::from(format!("launcher-row-{pos}")))
                    .key_stop()
                    .a11y(Role::Button, entry.name.clone())
                    .cursor_pointer()
                    .h(px(36.0))
                    .px(theme::s_8())
                    .rounded(theme::r_8())
                    .bg(if is_sel {
                        theme::selection()
                    } else {
                        theme::clear()
                    })
                    .hover(|s| s.bg(theme::wash()))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(theme::s_8())
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        launch_target_async(target.clone(), String::new(), is_aumid);
                        this.close(window, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::s_8())
                            .min_w_0()
                            .child(icon)
                            .child(
                                div()
                                    .text_size(theme::fs_13())
                                    .font_weight(if is_sel {
                                        theme::FW_STRONG
                                    } else {
                                        gpui::FontWeight::NORMAL
                                    })
                                    .text_color(theme::text())
                                    .truncate()
                                    .child(entry.name.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme::fs_11())
                            .text_color(theme::text_subtle())
                            .child(entry.category.clone()),
                    )
                    .into_any_element(),
            );
        }

        div()
            .flex_1()
            .flex()
            .flex_col()
            .gap(theme::s_2())
            .overflow_hidden()
            .children(rows)
            .into_any_element()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "renders the Start footer with Arke Files, Lock, Power menu, and inline danger confirmation"
    )]
    fn render_power_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let power_label = |action: PowerAction| match action {
            PowerAction::Lock => "Lock",
            PowerAction::Sleep => "Sleep",
            PowerAction::Restart => "Restart",
            PowerAction::Shutdown => "Shut down",
        };
        if let Some(action) = self.pending_power_confirm {
            let label = power_label(action);
            return div()
                .flex()
                .items_center()
                .justify_between()
                .gap(theme::s_8())
                .px(theme::s_12())
                .py(theme::s_8())
                .rounded(theme::r_8())
                .bg(theme::card())
                .border_1()
                .border_color(theme::danger_line())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(theme::s_8())
                        .child(art::ui_icon(Icon::Power, theme::icon(), theme::danger()))
                        .child(
                            div()
                                .text_size(theme::fs_12())
                                .font_weight(theme::FW_STRONG)
                                .text_color(theme::danger())
                                .child(format!("Confirm {label}?")),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(theme::s_8())
                        .child(
                            Button::new("pwr-cancel", "Cancel")
                                .variant(ButtonVariant::Subtle)
                                .size(ButtonSize::Small)
                                .key_stop()
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.pending_power_confirm = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("pwr-confirm", label)
                                .variant(ButtonVariant::Danger)
                                .size(ButtonSize::Small)
                                .key_stop()
                                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                    run_power_action_async(action);
                                    this.close(window, cx);
                                })),
                        ),
                )
                .into_any_element();
        }

        if self.show_power_menu {
            return div()
                .flex()
                .items_center()
                .justify_end()
                .gap(theme::s_6())
                .pt(theme::s_8())
                .border_t_1()
                .border_color(theme::line())
                .child(
                    Button::new("pwr-sleep", "Sleep")
                        .variant(ButtonVariant::Subtle)
                        .size(ButtonSize::Small)
                        .key_stop()
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            run_power_action_async(PowerAction::Sleep);
                            this.close(window, cx);
                        })),
                )
                .child(
                    Button::new("pwr-lock", "Lock")
                        .variant(ButtonVariant::Subtle)
                        .size(ButtonSize::Small)
                        .key_stop()
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            run_power_action_async(PowerAction::Lock);
                            this.close(window, cx);
                        })),
                )
                .child(
                    Button::new("pwr-restart", "Restart")
                        .variant(ButtonVariant::Subtle)
                        .size(ButtonSize::Small)
                        .key_stop()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.pending_power_confirm = Some(PowerAction::Restart);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("pwr-shutdown", "Shut down")
                        .variant(ButtonVariant::Danger)
                        .size(ButtonSize::Small)
                        .key_stop()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.pending_power_confirm = Some(PowerAction::Shutdown);
                            cx.notify();
                        })),
                )
                .into_any_element();
        }

        div()
            .flex()
            .items_center()
            .justify_between()
            .pt(theme::s_8())
            .border_t_1()
            .border_color(theme::line())
            .child(
                div()
                    .id("launcher-arke-files")
                    .key_stop()
                    .a11y(Role::Button, "Open Arke Files")
                    .cursor_pointer()
                    .h(theme::h_ctl_md())
                    .px(theme::s_8())
                    .rounded(theme::r_8())
                    .hover(|s| s.bg(theme::wash()))
                    .flex()
                    .items_center()
                    .gap(theme::s_8())
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        launch_arke_files();
                        this.close(window, cx);
                    }))
                    .child(art::place_icon(PlaceArt::Home, px(18.0)))
                    .child(
                        div()
                            .text_size(theme::fs_13())
                            .font_weight(theme::FW_STRONG)
                            .text_color(theme::text())
                            .child("Arke Files"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_4())
                    .child(
                        div()
                            .id("launcher-lock-btn")
                            .key_stop()
                            .a11y(Role::Button, "Lock computer")
                            .cursor_pointer()
                            .size(px(32.0))
                            .rounded(theme::r_8())
                            .hover(|s| s.bg(theme::wash()))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                run_power_action_async(PowerAction::Lock);
                                this.close(window, cx);
                            }))
                            .child(art::ui_icon(Icon::Lock, theme::icon(), theme::text_muted())),
                    )
                    .child(
                        div()
                            .id("launcher-power-btn")
                            .key_stop()
                            .a11y(Role::Button, "Power options")
                            .cursor_pointer()
                            .size(px(32.0))
                            .rounded(theme::r_8())
                            .hover(|s| s.bg(theme::wash()))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.show_power_menu = !this.show_power_menu;
                                cx.notify();
                            }))
                            .child(art::ui_icon(
                                Icon::Power,
                                theme::icon(),
                                theme::text_muted(),
                            )),
                    ),
            )
            .into_any_element()
    }
}

impl Focusable for LauncherView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for LauncherView {
    #[expect(
        clippy::too_many_lines,
        reason = "renders the transparent-shadow Windows 11/RustyFiles Start launcher card with neutral search bar, pinned grid, all-apps list, and power footer"
    )]
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body: AnyElement = if !self.query.trim().is_empty() {
            if self.filtered.is_empty() {
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(theme::s_8())
                    .child(art::ui_icon(
                        Icon::Search,
                        theme::icon_empty(),
                        theme::text_subtle(),
                    ))
                    .child(
                        div()
                            .text_size(theme::fs_13())
                            .text_color(theme::text_subtle())
                            .child("No matching apps found"),
                    )
                    .into_any_element()
            } else {
                self.render_search_list(cx)
            }
        } else if self.show_all_apps {
            if self.loading {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(theme::fs_13())
                    .text_color(theme::text_subtle())
                    .child("Loading apps…")
                    .into_any_element()
            } else {
                self.render_all_apps_list(cx)
            }
        } else {
            self.render_pinned_grid(cx)
        };

        // Transparent outer frame holding Arke's `elev_menu()` soft drop shadow (zero white corners).
        div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .ui_font()
            .size_full()
            .p(px(LAUNCHER_SHADOW_PAD))
            .bg(theme::clear())
            .child(
                div()
                    .size_full()
                    .bg(theme::overlay())
                    .text_color(theme::text())
                    .border_1()
                    .border_color(theme::line())
                    .rounded(theme::r_12())
                    .shadow(theme::elev_menu())
                    .p(theme::s_16())
                    .flex()
                    .flex_col()
                    .gap(theme::s_12())
                    // Clean neutral search box (no alarm-red border!)
                    .child(
                        div()
                            .h(px(36.0))
                            .px(theme::s_12())
                            .rounded(theme::r_8())
                            .bg(theme::card())
                            .border_1()
                            .border_color(theme::line_strong())
                            .flex()
                            .items_center()
                            .gap(theme::s_8())
                            .child(art::ui_icon(
                                Icon::Search,
                                theme::icon(),
                                theme::text_muted(),
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(theme::fs_13())
                                    .text_color(if self.query.is_empty() {
                                        theme::text_subtle()
                                    } else {
                                        theme::text()
                                    })
                                    .child(if self.query.is_empty() {
                                        "Search apps…".to_owned()
                                    } else {
                                        self.query.clone()
                                    }),
                            )
                            .when(!self.query.is_empty(), |el| {
                                el.child(
                                    div()
                                        .id("launcher-clear-query")
                                        .key_stop()
                                        .a11y(Role::Button, "Clear search")
                                        .cursor_pointer()
                                        .size(px(22.0))
                                        .rounded(theme::r_4())
                                        .hover(|s| s.bg(theme::wash()))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                            this.query.clear();
                                            this.recompute_filter();
                                            cx.notify();
                                        }))
                                        .child(art::ui_icon(
                                            Icon::Close,
                                            px(12.0),
                                            theme::text_muted(),
                                        )),
                                )
                            }),
                    )
                    .child(body)
                    .child(self.render_power_bar(cx)),
            )
    }
}
