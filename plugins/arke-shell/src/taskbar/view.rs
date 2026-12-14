//! Clean Windows 11-style full-width bottom Taskbar GPUI view matching Arke's design language
//! (`docs/design.md`) and RustyFiles' proportions & polish (NO floating dock):
//!
//! - Exact Windows 11 **`48 logical px`** height, DPI-scaled (`scale_factor`), square edge-to-edge
//!   corners, matching Windows' live light/dark theme and user accent color.
//! - Imports the user's real Windows taskbar pins on first run + crisp `64×64` high-DPI icons via
//!   `IShellItemImageFactory` (`arke_platform::windows::icons::file_icon`).
//! - Balanced 3-zone Windows 11 geometry:
//!   - Left: clean & uncluttered (right-click empty space opens Taskbar Menu: Task Manager,
//!     Settings, Restore Explorer, Exit).
//!   - Center: crisp 2×2 four-tile Start emblem, `Icon::Search`, and `40×40` pinned + running app
//!     buttons (`24×24` crisp icons, `16×3` accent active pill / `6×3` subtle running dot, right-
//!     click App Context Menu).
//!   - Right: System Tray strip + `^` overflow, conditional `Icon::Drive` safe-eject button,
//!     `Icon::Globe` + `Icon::Volume`/`Icon::VolumeMuted` Quick Controls pill (scroll wheel adjusts
//!     volume in 4% steps!), `20 px` hairline divider, crisp 2-line tabular Clock & Date,
//!     `Icon::Settings` button, and Show Desktop right-edge sliver.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use arke_shellguard::tbwork::{self, Rect};
use arke_ui::a11y::A11yExt as _;
use arke_ui::assets::Icon;
use arke_ui::components::{Button, ButtonSize, ButtonVariant, Switch};
use arke_ui::keynav::KeyStop as _;
use arke_ui::place_art::PlaceArt;
use arke_ui::theme::{self, UiFont as _};
use gpui::{
    AnyElement, App, AppContext as _, Bounds, ClickEvent, Context, FocusHandle, Focusable,
    KeyDownEvent, MouseButton, MouseDownEvent, ObjectFit, RenderImage, Role, ScrollDelta,
    ScrollEvent, SharedString, Window, WindowBounds, WindowHandle, WindowOptions, div, img, point,
    prelude::*, px, size,
};
use image::RgbaImage;

use crate::art;
use crate::config::{self, PinnedApp, ShellConfig};
use crate::desktop::view::{DesktopView, spawn_desktop_covers};
use crate::host::{GuardBridge, HostOptions, ShellMode};
use crate::keys::hook::KeyboardHook;
use crate::keys::machine::ShellShortcut;
use crate::launcher::launch::{launch_arke_files, launch_target_async};
use crate::launcher::view::{CloseCallback, LAUNCHER_SHADOW_PAD, LauncherView};
use crate::shell_mode::minimized::MinimizedMetricsGuard;
use crate::shell_mode::run_dialog::RunDialogView;
use crate::shell_mode::snip::{SnipOverlayView, capture_screen_rect};
use crate::shell_mode::switch_ui::ShellSwitchView;
use crate::shell_mode::switcher::SwitcherView;
use crate::taskbar::control_centre::{
    SystemStatus, calendar_month_with_offset, eject_drive_async, poll_system_status,
    set_master_volume_async, toggle_master_mute_async,
};
use crate::taskbar::model::{AppIconBitmap, RunningWindow, TaskbarSlot, build_slots_stable};
use crate::taskbar::pins::discover_windows_taskbar_pins;
use crate::taskbar::windows::{
    TASKBAR_ICON_LOGICAL_PX, WindowTracker, activate_window, capture_window_thumbnail,
    close_window, find_own_window_by_title, load_crisp_icon_bitmap, primary_monitor_scale,
    style_and_position_taskbar_window, toggle_or_activate_window, toggle_show_desktop,
};
use crate::tray::host::{TrayHost, is_owner_alive, send_tray_click};
use crate::tray::model::{TrayIconFrame, TrayModel};

const TASKBAR_TITLE: &str = "Arke Shell Taskbar";
const LAUNCHER_TITLE: &str = "Arke App Launcher";
const FLYOUT_TITLE: &str = "Arke Shell Flyout";
const SWITCHER_TITLE: &str = "Arke Window Switcher";
const RUN_TITLE: &str = "Arke Run";
const SWITCH_TITLE: &str = "Arke Shell Mode";

#[derive(Clone, Debug, PartialEq, Eq)]
enum ActiveFlyout {
    None,
    TrayOverflow,
    ControlCentre,
    Calendar,
    ShellSettings,
    TaskbarMenu,
    AppMenu {
        slot_id: String,
        anchor_x_logical: i32,
    },
    WindowPreview {
        slot_id: String,
        anchor_x_logical: i32,
        from_hover: bool,
    },
}

struct CachedImage {
    key: String,
    image: Arc<RenderImage>,
}

/// Root GPUI view for the Windows 11-style bottom taskbar.
pub(crate) struct TaskbarView {
    focus: FocusHandle,
    config: ShellConfig,
    guard: Arc<GuardBridge>,
    keys: Arc<KeyboardHook>,
    _win_tracker: WindowTracker,
    _tray_host: Option<TrayHost>,
    _minimized_guard: Option<MinimizedMetricsGuard>,
    running_windows: Vec<RunningWindow>,
    unpinned_order: Vec<String>,
    slots: Vec<TaskbarSlot>,
    app_icons: HashMap<String, CachedImage>,
    tray: TrayModel,
    tray_icons: HashMap<String, CachedImage>,
    system: SystemStatus,
    hovered_label: Option<String>,
    hover_gen: u64,
    preview_close_gen: u64,
    preview_hovered: bool,
    preview_gen: u64,
    preview_thumbs: HashMap<isize, Arc<RenderImage>>,
    calendar_month_offset: i32,
    active_flyout: ActiveFlyout,
    flyout_gen: u64,
    flyout_window: Option<WindowHandle<FlyoutHostView>>,
    launcher_window: Option<WindowHandle<LauncherView>>,
    switcher_window: Option<WindowHandle<SwitcherView>>,
    run_window: Option<WindowHandle<RunDialogView>>,
    snip_window: Option<WindowHandle<SnipOverlayView>>,
    switch_window: Option<WindowHandle<ShellSwitchView>>,
    desktop_windows: Vec<WindowHandle<DesktopView>>,
    show_desktop_minimized: Vec<isize>,
    status_toast: Option<String>,
    monitor_bounds: Rect,
    dpi_scale: f32,
}

impl TaskbarView {
    #[expect(
        clippy::too_many_lines,
        reason = "wires up background channels, Windows pins import, timers, and initial taskbar state"
    )]
    fn new(
        opts: &HostOptions,
        guard: Arc<GuardBridge>,
        monitor_bounds: Rect,
        dpi_scale: f32,
        cx: &mut Context<Self>,
    ) -> Self {
        let cfg = config::load();
        let intercept_win = opts.mode == ShellMode::Shell || cfg.enable_win_key;
        let keys = Arc::new(KeyboardHook::start(
            opts.mode == ShellMode::Shell,
            intercept_win,
        ));
        let win_tracker = WindowTracker::start(dpi_scale);
        let tray_host = cfg.enable_tray_host.then(|| TrayHost::start(opts.mode));

        let win_rx = win_tracker.receiver().clone();
        let key_rx = keys.receiver().clone();
        let tray_rx = tray_host.as_ref().map(|h| h.receiver().clone());

        // Import Windows taskbar pins on first launch (when `pinned_apps` is empty) AND load
        // crisp 64×64 icons for every pinned app off the UI thread.
        let initial_pins = cfg.pinned_apps.clone();
        let (pin_tx, pin_rx) = flume::bounded(1);
        arke_platform::spawn_thread("shell-pins-init", move || {
            let pins = if initial_pins.is_empty() {
                discover_windows_taskbar_pins()
            } else {
                initial_pins
            };
            let mut bmps = Vec::new();
            for p in &pins {
                if p.target.is_empty() {
                    continue;
                }
                let p_path = Path::new(&p.target);
                // Prefer resolved executable icon for `.lnk` pins so Windows doesn't bake a
                // shortcut arrow overlay onto taskbar icons.
                #[cfg(windows)]
                let bmp = if p_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
                {
                    crate::taskbar::pins::resolve_lnk_target(p_path)
                        .and_then(|resolved| {
                            load_crisp_icon_bitmap(&resolved, TASKBAR_ICON_LOGICAL_PX, dpi_scale)
                        })
                        .or_else(|| {
                            load_crisp_icon_bitmap(p_path, TASKBAR_ICON_LOGICAL_PX, dpi_scale)
                        })
                } else {
                    load_crisp_icon_bitmap(p_path, TASKBAR_ICON_LOGICAL_PX, dpi_scale)
                };
                #[cfg(not(windows))]
                let bmp = load_crisp_icon_bitmap(p_path, TASKBAR_ICON_LOGICAL_PX, dpi_scale);

                if let Some(bmp) = bmp {
                    let key = crate::taskbar::model::normalize_app_key(&p.target);
                    bmps.push((key, bmp));
                }
            }
            let _ = pin_tx.send((pins, bmps));
        });
        cx.spawn(async move |this, cx| {
            if let Ok((pins, bmps)) = pin_rx.recv_async().await {
                let _ = this.update(cx, |this, cx| {
                    if this.config.pinned_apps.is_empty() && !pins.is_empty() {
                        this.config.pinned_apps = pins;
                        this.slots = build_slots_stable(
                            &this.config.pinned_apps,
                            &this.running_windows,
                            &mut this.unpinned_order,
                        );
                    }
                    for (key, bmp) in bmps {
                        if let Some(img_arc) = bitmap_to_render_image(&bmp) {
                            let sig = format!("pin:{key}:{}x{}", bmp.width, bmp.height);
                            if let Some(old) = this.app_icons.insert(
                                key,
                                CachedImage {
                                    key: sig,
                                    image: img_arc,
                                },
                            ) {
                                drop_render_image(old.image, cx);
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();

        // Apply opt-in Explorer taskbar hiding ONLY when configured AND guard is verified alive.
        if cfg.hide_windows_taskbar && guard.is_guard_alive() {
            let guard_bg = Arc::clone(&guard);
            let bar_device_h = (cfg.taskbar_height_px as f32 * dpi_scale).round() as i32;
            arke_platform::spawn_thread("shell-tb-hide-init", move || {
                let _ = guard_bg.hide_explorer_taskbar(bar_device_h);
            });
        }

        // Stream live window snapshots off the UI thread.
        cx.spawn(async move |this, cx| {
            while let Ok(windows) = win_rx.recv_async().await {
                if this
                    .update(cx, |this, cx| {
                        this.apply_running_windows(windows, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        // Stream notification-area icon updates off the UI thread.
        if let Some(rx) = tray_rx {
            cx.spawn(async move |this, cx| {
                while let Ok(ev) = rx.recv_async().await {
                    if this
                        .update(cx, |this, cx| {
                            if this.tray.apply(ev) {
                                this.sync_tray_images(cx);
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();
        }

        // Stream lock-free keyboard hook shortcuts (`Win`, `Win+D`, `Win+E`, etc.).
        cx.spawn(async move |this, cx| {
            while let Ok(shortcut) = key_rx.recv_async().await {
                if this
                    .update(cx, |this, cx| {
                        this.handle_shortcut(shortcut, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        // 250 ms keyboard hook heartbeat + periodic 2 s system status & dead-tray prune poll.
        let keys_hb = Arc::clone(&keys);
        cx.spawn(async move |this, cx| {
            let mut ticks: u64 = 0;
            loop {
                keys_hb.heartbeat();
                if ticks.is_multiple_of(8) {
                    let status = cx
                        .background_spawn(async move { poll_system_status() })
                        .await;
                    if this
                        .update(cx, |this, cx| {
                            this.system = status;
                            this.tray.prune_dead(is_owner_alive);
                            cx.notify();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                ticks = ticks.wrapping_add(1);
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
            }
        })
        .detach();

        let minimized_guard = (opts.mode == ShellMode::Shell).then(MinimizedMetricsGuard::activate);
        let mut desktop_windows = Vec::new();
        if opts.mode == ShellMode::Shell || cfg.enable_desktop_cover {
            desktop_windows = spawn_desktop_covers(cfg.taskbar_height_px, cx);
        }

        let mut view = Self {
            focus: cx.focus_handle(),
            config: cfg,
            guard,
            keys,
            _win_tracker: win_tracker,
            _tray_host: tray_host,
            _minimized_guard: minimized_guard,
            running_windows: Vec::new(),
            unpinned_order: Vec::new(),
            slots: Vec::new(),
            app_icons: HashMap::new(),
            tray: TrayModel::default(),
            tray_icons: HashMap::new(),
            system: poll_system_status(),
            hovered_label: None,
            hover_gen: 0,
            preview_close_gen: 0,
            preview_hovered: false,
            preview_gen: 0,
            preview_thumbs: HashMap::new(),
            calendar_month_offset: 0,
            active_flyout: ActiveFlyout::None,
            flyout_gen: 0,
            flyout_window: None,
            launcher_window: None,
            switcher_window: None,
            run_window: None,
            snip_window: None,
            switch_window: None,
            desktop_windows,
            show_desktop_minimized: Vec::new(),
            status_toast: None,
            monitor_bounds,
            dpi_scale,
        };
        view.slots = build_slots_stable(
            &view.config.pinned_apps,
            &view.running_windows,
            &mut view.unpinned_order,
        );
        view
    }

    fn logical_monitor(&self) -> (f32, f32, f32, f32) {
        let s = self.dpi_scale.max(1.0);
        (
            self.monitor_bounds.left as f32 / s,
            self.monitor_bounds.top as f32 / s,
            self.monitor_bounds.width() as f32 / s,
            self.monitor_bounds.height() as f32 / s,
        )
    }

    fn apply_running_windows(&mut self, windows: Vec<RunningWindow>, cx: &mut Context<Self>) {
        self.running_windows = windows;
        self.slots = build_slots_stable(
            &self.config.pinned_apps,
            &self.running_windows,
            &mut self.unpinned_order,
        );

        let active_ids: std::collections::HashSet<&str> =
            self.slots.iter().map(|s| s.id.as_str()).collect();
        let stale_keys: Vec<String> = self
            .app_icons
            .keys()
            .filter(|k| !active_ids.contains(k.as_str()))
            .cloned()
            .collect();
        for key in stale_keys {
            if let Some(old) = self.app_icons.remove(&key) {
                drop_render_image(old.image, cx);
            }
        }

        for slot in &self.slots {
            if let Some(bmp) = &slot.icon {
                let sig = format!("run:{}:{}x{}", slot.id, bmp.width, bmp.height);
                // Keep a crisp 64×64 pin icon if already cached unless the running bitmap is equal/larger.
                let needs_update = self
                    .app_icons
                    .get(&slot.id)
                    .is_none_or(|c| !c.key.starts_with("pin:") && c.key != sig);
                if needs_update
                    && let Some(img_arc) = bitmap_to_render_image(bmp)
                    && let Some(old) = self.app_icons.insert(
                        slot.id.clone(),
                        CachedImage {
                            key: sig,
                            image: img_arc,
                        },
                    )
                {
                    drop_render_image(old.image, cx);
                }
            }
        }
        cx.notify();
    }

    fn sync_tray_images(&mut self, cx: &mut Context<Self>) {
        let (vis, ovf) = self
            .tray
            .partition(&self.config.tray_order, &self.config.hidden_tray_ids);
        let mut live_ids = std::collections::HashSet::new();
        for item in vis.into_iter().chain(ovf) {
            live_ids.insert(item.id.clone());
            if let Some(frame) = &item.icon {
                let needs = self
                    .tray_icons
                    .get(&item.id)
                    .is_none_or(|c| c.key != frame.image_key);
                if needs
                    && let Some(img_arc) = tray_frame_to_render_image(frame)
                    && let Some(old) = self.tray_icons.insert(
                        item.id.clone(),
                        CachedImage {
                            key: frame.image_key.clone(),
                            image: img_arc,
                        },
                    )
                {
                    drop_render_image(old.image, cx);
                }
            }
        }
        let stale: Vec<String> = self
            .tray_icons
            .keys()
            .filter(|k| !live_ids.contains(*k))
            .cloned()
            .collect();
        for k in stale {
            if let Some(old) = self.tray_icons.remove(&k) {
                drop_render_image(old.image, cx);
            }
        }
    }

    fn handle_shortcut(&mut self, shortcut: ShellShortcut, cx: &mut Context<Self>) {
        match shortcut {
            ShellShortcut::ToggleLauncher => self.toggle_launcher(cx),
            ShellShortcut::ShowDesktop => {
                toggle_show_desktop(&mut self.show_desktop_minimized);
            }
            ShellShortcut::OpenArke => launch_arke_files(),
            ShellShortcut::OpenRunDialog => self.open_run_dialog(cx),
            ShellShortcut::ToggleSwitcher => self.toggle_or_cycle_switcher(cx),
            ShellShortcut::OpenSnip => self.open_snip_overlay(cx),
        }
    }

    fn toggle_or_cycle_switcher(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = &self.switcher_window {
            let _ = handle.update(cx, |view, _, cx| view.cycle_next(cx));
            return;
        }
        let (ml, mt, mw, mh) = self.logical_monitor();
        let width = 520.0;
        let height = 340.0;
        let left = ml + (mw - width) / 2.0;
        let top = mt + (mh - height) / 2.0;
        let options = popup_window_options(SWITCHER_TITLE, left, top, width, height);
        let parent = cx.entity().downgrade();
        let on_close: CloseCallback = Arc::new(move |window, cx| {
            window.remove_window();
            if let Some(p) = parent.upgrade() {
                p.update(cx, |this, cx| {
                    this.switcher_window = None;
                    cx.notify();
                });
            }
        });
        let wins = self.running_windows.clone();
        if let Ok(handle) = cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| SwitcherView::new(wins, on_close, cx));
            let focus = view.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            view
        }) {
            self.switcher_window = Some(handle);
        }
    }

    fn open_run_dialog(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.run_window.take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        let (ml, mt, _, mh) = self.logical_monitor();
        let width = 440.0;
        let height = 168.0;
        let bar_h = self.config.taskbar_height_px as f32;
        let left = ml + 20.0;
        let top = mt + mh - bar_h - height - 14.0;
        let options = popup_window_options(RUN_TITLE, left, top, width, height);
        let parent = cx.entity().downgrade();
        let on_close: CloseCallback = Arc::new(move |window, cx| {
            window.remove_window();
            if let Some(p) = parent.upgrade() {
                p.update(cx, |this, cx| {
                    this.run_window = None;
                    cx.notify();
                });
            }
        });
        if let Ok(handle) = cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| RunDialogView::new(on_close, cx));
            let focus = view.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            view
        }) {
            self.run_window = Some(handle);
        }
    }

    fn open_snip_overlay(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.snip_window.take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        let rect = self.monitor_bounds;
        let (ml, mt, mw, mh) = self.logical_monitor();
        let (tx, rx) = flume::bounded(1);
        arke_platform::spawn_thread("shell-snip-grab", move || {
            let _ = tx.send(capture_screen_rect(rect).map(Arc::new));
        });
        cx.spawn(async move |this, cx| {
            let Ok(Some(capture)) = rx.recv_async().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let options = WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(ml), px(mt)),
                        size(px(mw), px(mh)),
                    ))),
                    titlebar: None,
                    focus: true,
                    kind: gpui::WindowKind::PopUp,
                    is_movable: false,
                    is_resizable: false,
                    is_minimizable: false,
                    ..Default::default()
                };
                let parent = cx.entity().downgrade();
                let on_close: CloseCallback = Arc::new(move |window, cx| {
                    window.remove_window();
                    if let Some(p) = parent.upgrade() {
                        p.update(cx, |this, cx| {
                            this.snip_window = None;
                            cx.notify();
                        });
                    }
                });
                if let Ok(handle) = cx.open_window(options, move |window, cx| {
                    let view = cx.new(|cx| SnipOverlayView::new(capture, on_close, cx));
                    let focus = view.read(cx).focus_handle(cx);
                    window.focus(&focus, cx);
                    view
                }) {
                    this.snip_window = Some(handle);
                }
            });
        })
        .detach();
    }

    fn open_shell_switch_modal(&mut self, cx: &mut Context<Self>) {
        self.close_flyout(cx);
        if let Some(handle) = self.switch_window.take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        let (ml, mt, mw, mh) = self.logical_monitor();
        let width = 520.0;
        let height = 310.0;
        let left = ml + (mw - width) / 2.0;
        let top = mt + (mh - height) / 2.0;
        let options = popup_window_options(SWITCH_TITLE, left, top, width, height);
        let parent = cx.entity().downgrade();
        let on_close: CloseCallback = Arc::new(move |window, cx| {
            window.remove_window();
            if let Some(p) = parent.upgrade() {
                p.update(cx, |this, cx| {
                    this.switch_window = None;
                    cx.notify();
                });
            }
        });
        if let Ok(handle) = cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| ShellSwitchView::new(on_close, cx));
            let focus = view.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            view
        }) {
            self.switch_window = Some(handle);
        }
    }

    fn toggle_launcher(&mut self, cx: &mut Context<Self>) {
        self.close_flyout(cx);
        if let Some(handle) = self.launcher_window.take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
            cx.notify();
            return;
        }
        let (ml, mt, mw, mh) = self.logical_monitor();
        let bar_h = self.config.taskbar_height_px as f32;
        let width = 560.0;
        let height = 476.0;
        let left = ml + (mw - width) / 2.0;
        let top = mt + mh - bar_h - height - 12.0;
        let options = popup_window_options(LAUNCHER_TITLE, left, top, width, height);
        let pinned_apps = self.config.pinned_apps.clone();
        let parent = cx.entity().downgrade();
        let on_close: CloseCallback = Arc::new(move |window, cx| {
            window.remove_window();
            if let Some(p) = parent.upgrade() {
                p.update(cx, |this, cx| {
                    this.launcher_window = None;
                    cx.notify();
                });
            }
        });
        if let Ok(handle) = cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| LauncherView::new(pinned_apps, window, cx, on_close));
            let focus = view.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            view
        }) {
            self.launcher_window = Some(handle);
        }
        cx.notify();
    }

    fn release_preview_thumbs(&mut self, cx: &mut Context<Self>) {
        let old: Vec<Arc<RenderImage>> = self.preview_thumbs.drain().map(|(_, v)| v).collect();
        if !old.is_empty() {
            cx.defer(move |cx| {
                for img_arc in old {
                    cx.drop_image(img_arc, None);
                }
            });
        }
    }

    fn capture_preview_thumbs_for(&mut self, slot_id: &str, cx: &mut Context<Self>) {
        self.preview_gen = self.preview_gen.wrapping_add(1);
        let my_gen = self.preview_gen;
        self.release_preview_thumbs(cx);

        let hwnds: Vec<isize> = self
            .slots
            .iter()
            .find(|s| s.id == slot_id)
            .map_or_default(|s| s.windows.iter().take(5).map(|w| w.hwnd).collect());
        if hwnds.is_empty() {
            return;
        }
        let max_w = (200.0 * self.dpi_scale.max(1.0)).round() as u32;
        let max_h = (112.0 * self.dpi_scale.max(1.0)).round() as u32;
        let (tx, rx) = flume::bounded(hwnds.len());
        arke_platform::spawn_thread("shell-win-thumbs", move || {
            for hwnd in hwnds {
                if let Some(bmp) = capture_window_thumbnail(hwnd, max_w, max_h) {
                    let _ = tx.send((hwnd, bmp));
                }
            }
        });
        cx.spawn(async move |this, cx| {
            while let Ok((hwnd, bmp)) = rx.recv_async().await {
                if this
                    .update(cx, |this, cx| {
                        if this.preview_gen != my_gen {
                            return;
                        }
                        if let Some(img_arc) = bitmap_to_render_image(&bmp) {
                            if let Some(old) = this.preview_thumbs.insert(hwnd, img_arc) {
                                drop_render_image(old, cx);
                            }
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn schedule_preview_close(&mut self, delay_ms: u64, cx: &mut Context<Self>) {
        self.preview_close_gen = self.preview_close_gen.wrapping_add(1);
        let my_gen = self.preview_close_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(delay_ms))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.preview_close_gen == my_gen
                    && !this.preview_hovered
                    && matches!(
                        this.active_flyout,
                        ActiveFlyout::WindowPreview {
                            from_hover: true,
                            ..
                        }
                    )
                {
                    this.close_flyout(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn close_flyout(&mut self, cx: &mut Context<Self>) {
        self.flyout_gen = self.flyout_gen.wrapping_add(1);
        self.preview_gen = self.preview_gen.wrapping_add(1);
        self.preview_hovered = false;
        self.release_preview_thumbs(cx);
        self.active_flyout = ActiveFlyout::None;
        if let Some(handle) = self.flyout_window.take() {
            cx.spawn(async move |_, cx| {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            })
            .detach();
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "computes anchored popup geometry and opens flyout asynchronously after TaskbarView borrow ends"
    )]
    fn toggle_flyout(&mut self, target: ActiveFlyout, cx: &mut Context<Self>) {
        if let Some(handle) = self.launcher_window.take() {
            cx.spawn(async move |_, cx| {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            })
            .detach();
        }
        let same_preview = matches!(
            (&self.active_flyout, &target),
            (
                ActiveFlyout::WindowPreview {
                    slot_id: a,
                    from_hover: true,
                    ..
                },
                ActiveFlyout::WindowPreview {
                    slot_id: b,
                    from_hover: true,
                    ..
                }
            ) if a == b
        );
        if same_preview {
            return;
        }
        if self.active_flyout == target {
            self.close_flyout(cx);
            cx.notify();
            return;
        }
        self.close_flyout(cx);
        let generation = self.flyout_gen;
        if matches!(target, ActiveFlyout::Calendar) {
            self.calendar_month_offset = 0;
        }
        self.active_flyout = target.clone();

        let (ml, mt, mw, mh) = self.logical_monitor();
        let bar_h = self.config.taskbar_height_px as f32;
        let (width, height, left, focus_popup) = match &target {
            ActiveFlyout::TrayOverflow => (240.0, 180.0, ml + mw - 240.0 - 12.0, true),
            ActiveFlyout::ControlCentre => (340.0, 260.0, ml + mw - 340.0 - 12.0, true),
            ActiveFlyout::Calendar => (316.0, 344.0, ml + mw - 316.0 - 12.0, true),
            ActiveFlyout::ShellSettings => (348.0, 360.0, ml + mw - 348.0 - 12.0, true),
            ActiveFlyout::TaskbarMenu => (220.0, 172.0, ml + 12.0, true),
            ActiveFlyout::AppMenu {
                anchor_x_logical, ..
            } => {
                let w = 228.0;
                let x = (*anchor_x_logical as f32 - w / 2.0).clamp(ml + 8.0, ml + mw - w - 8.0);
                (w, 168.0, x, true)
            }
            ActiveFlyout::WindowPreview {
                slot_id,
                anchor_x_logical,
                from_hover,
            } => {
                let count = self
                    .slots
                    .iter()
                    .find(|s| s.id == *slot_id)
                    .map_or(1, |s| s.windows.len())
                    .clamp(1, 5);
                let w = (count as f32) * 216.0 + (count.saturating_sub(1) as f32) * 8.0 + 24.0;
                let h = 178.0;
                let x = (*anchor_x_logical as f32 - w / 2.0).clamp(ml + 8.0, ml + mw - w - 8.0);
                self.capture_preview_thumbs_for(slot_id, cx);
                (w, h, x, !*from_hover)
            }
            ActiveFlyout::None => return,
        };
        let top = mt + mh - bar_h - height - 10.0;
        let options =
            popup_window_options_focus(FLYOUT_TITLE, left, top, width, height, focus_popup);
        let taskbar_entity = cx.entity();
        // Open the flyout on the next microtask AFTER `TaskbarView`'s mutable borrow ends so
        // `FlyoutHostView::render` can safely call `self.taskbar.read(cx)` on its initial draw.
        cx.spawn(async move |this, cx| {
            let opened = cx.update(|cx| {
                cx.open_window(options, move |window, cx| {
                    let view = cx.new(|cx| {
                        FlyoutHostView::new(
                            target,
                            generation,
                            focus_popup,
                            taskbar_entity,
                            window,
                            cx,
                        )
                    });
                    if focus_popup {
                        let focus = view.read(cx).focus_handle(cx);
                        window.focus(&focus, cx);
                    }
                    view
                })
            });
            if let Ok(handle) = opened {
                let stale = this
                    .update(cx, |this, cx| {
                        if this.flyout_gen == generation {
                            this.flyout_window = Some(handle);
                            cx.notify();
                            false
                        } else {
                            true
                        }
                    })
                    .unwrap_or(true);
                if stale {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn persist_config(&self) {
        let cfg = self.config.clone();
        arke_platform::spawn_thread("shell-config-save", move || {
            let _ = config::save(&cfg);
        });
    }

    fn toggle_hide_explorer_taskbar(&mut self, next: bool, cx: &mut Context<Self>) {
        if next && !self.guard.is_guard_alive() {
            self.status_toast =
                Some("Safety guard offline — Explorer taskbar stays visible.".to_owned());
            cx.notify();
            return;
        }
        self.config.hide_windows_taskbar = next;
        self.persist_config();
        let guard = Arc::clone(&self.guard);
        let bar_device_h = (self.config.taskbar_height_px as f32 * self.dpi_scale).round() as i32;
        let (tx, rx) = flume::bounded(1);
        arke_platform::spawn_thread("shell-tb-toggle", move || {
            let res = if next {
                guard
                    .hide_explorer_taskbar(bar_device_h)
                    .map(|_| "Windows taskbar hidden (protected by arke-shellguard).".to_owned())
                    .map_err(|e| format!("Could not hide taskbar: {e}"))
            } else {
                GuardBridge::restore_explorer_taskbar()
                    .map(|_| "Windows taskbar restored.".to_owned())
                    .map_err(|e| format!("Could not restore taskbar: {e}"))
            };
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(msg) = rx.recv_async().await {
                let _ = this.update(cx, |this, cx| {
                    this.status_toast = Some(match msg {
                        Ok(ok) | Err(ok) => ok,
                    });
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn toggle_win_key(&mut self, next: bool, cx: &mut Context<Self>) {
        self.config.enable_win_key = next;
        let shell_mode = self.guard.mode() == ShellMode::Shell;
        self.keys.update_flags(shell_mode, shell_mode || next);
        self.persist_config();
        cx.notify();
    }

    fn toggle_desktop_cover(&mut self, next: bool, cx: &mut Context<Self>) {
        self.config.enable_desktop_cover = next;
        self.persist_config();
        for handle in self.desktop_windows.drain(..) {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        if next {
            self.desktop_windows = spawn_desktop_covers(self.config.taskbar_height_px, cx);
        }
        cx.notify();
    }

    fn toggle_pin_by_id(&mut self, slot_id: &str, cx: &mut Context<Self>) {
        let Some(slot) = self.slots.iter().find(|s| s.id == slot_id).cloned() else {
            return;
        };
        if slot.pinned {
            self.config.pinned_apps.retain(|p| {
                crate::taskbar::model::normalize_app_key(&p.target) != slot.id
                    && p.id.to_ascii_lowercase() != slot.id
            });
        } else if !slot.target.is_empty() {
            self.config.pinned_apps.push(PinnedApp {
                id: slot.id.clone(),
                name: slot.label.clone(),
                target: slot.target.clone(),
                args: slot.args.clone(),
            });
        }
        self.persist_config();
        self.slots = build_slots_stable(
            &self.config.pinned_apps,
            &self.running_windows,
            &mut self.unpinned_order,
        );
        cx.notify();
    }

    fn slot_center_x_logical(&self, ix: usize) -> i32 {
        let (ml, _, mw, _) = self.logical_monitor();
        let center_w = 84.0 + (self.slots.len() as f32) * 46.0;
        let start_x = ml + (mw - center_w) / 2.0;
        (start_x + 88.0 + (ix as f32) * 46.0 + 21.0).round() as i32
    }

    fn on_slot_click(&mut self, ix: usize, slot: &TaskbarSlot, cx: &mut Context<Self>) {
        if slot.windows.len() > 1 {
            let anchor_x = self.slot_center_x_logical(ix);
            self.toggle_flyout(
                ActiveFlyout::WindowPreview {
                    slot_id: slot.id.clone(),
                    anchor_x_logical: anchor_x,
                    from_hover: false,
                },
                cx,
            );
            return;
        }
        self.close_flyout(cx);
        if let Some(win) = slot.windows.first() {
            let hwnd = win.hwnd;
            arke_platform::spawn_thread("shell-activate", move || {
                toggle_or_activate_window(hwnd);
            });
        } else if !slot.target.is_empty() {
            launch_target_async(slot.target.clone(), slot.args.clone(), false);
        }
    }

    fn on_volume_wheel(&mut self, ev: &ScrollEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let dy = match ev.delta {
            ScrollDelta::Lines(pt) => pt.y,
            ScrollDelta::Pixels(pt) => f32::from(pt.y) / 24.0,
        };
        if dy.abs() < 0.01 {
            return;
        }
        let cur = i32::from(self.system.volume_pct.unwrap_or(50));
        let delta = if dy > 0.0 { 4 } else { -4 };
        let next = u8::try_from((cur + delta).clamp(0, 100)).unwrap_or(50);
        self.system.volume_pct = Some(next);
        self.system.muted = next == 0;
        set_master_volume_async(next);
        cx.notify();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "renders a Windows 11 taskbar app slot with crisp 28px icon, multi-window stack badge, and hover thumbnail trigger"
    )]
    fn render_app_slot(&self, ix: usize, slot: &TaskbarSlot, cx: &mut Context<Self>) -> AnyElement {
        let slot_open = slot.clone();
        let slot_id_menu = slot.id.clone();
        let slot_id_hover = slot.id.clone();
        let slot_close = slot.clone();
        let label_hover = slot.label.clone();
        let win_count = slot.windows.len();
        let has_windows = win_count > 0;
        let is_multi = win_count > 1;
        let active = slot.active;
        let is_arke = slot.label.eq_ignore_ascii_case("Arke");

        let icon_el: AnyElement = if let Some(cached) = self.app_icons.get(&slot.id) {
            img(Arc::clone(&cached.image))
                .size(px(TASKBAR_ICON_LOGICAL_PX))
                .object_fit(ObjectFit::Contain)
                .into_any_element()
        } else if is_arke {
            art::place_icon(PlaceArt::Home, px(TASKBAR_ICON_LOGICAL_PX))
        } else {
            art::ui_icon(Icon::WindowStart, px(22.0), theme::text_muted())
        };

        div()
            .id(SharedString::from(format!("tb-slot-{ix}")))
            .key_stop()
            .a11y(
                Role::Button,
                if is_multi {
                    format!("{} ({win_count} windows)", slot.label)
                } else {
                    slot.label.clone()
                },
            )
            .cursor_pointer()
            .relative()
            .w(px(42.0))
            .h(px(40.0))
            .rounded(theme::r_8())
            .bg(if active {
                theme::card()
            } else {
                theme::clear()
            })
            .border_1()
            .border_color(if active {
                theme::line()
            } else {
                theme::clear()
            })
            .hover(|s| s.bg(theme::wash()))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                this.hover_gen = this.hover_gen.wrapping_add(1);
                let my_hover_gen = this.hover_gen;
                if *hovered {
                    this.preview_close_gen = this.preview_close_gen.wrapping_add(1);
                    this.hovered_label = Some(label_hover.clone());
                    if has_windows
                        && matches!(
                            this.active_flyout,
                            ActiveFlyout::None | ActiveFlyout::WindowPreview { .. }
                        )
                    {
                        let target_id = slot_id_hover.clone();
                        let instant =
                            matches!(this.active_flyout, ActiveFlyout::WindowPreview { .. });
                        let delay_ms = if instant { 40 } else { 240 };
                        cx.spawn(async move |this, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(delay_ms))
                                .await;
                            let _ = this.update(cx, |this, cx| {
                                if this.hover_gen != my_hover_gen {
                                    return;
                                }
                                if matches!(
                                    this.active_flyout,
                                    ActiveFlyout::None | ActiveFlyout::WindowPreview { .. }
                                ) && let Some(cur_ix) =
                                    this.slots.iter().position(|s| s.id == target_id)
                                    && !this.slots[cur_ix].windows.is_empty()
                                {
                                    let anchor_x = this.slot_center_x_logical(cur_ix);
                                    this.toggle_flyout(
                                        ActiveFlyout::WindowPreview {
                                            slot_id: target_id,
                                            anchor_x_logical: anchor_x,
                                            from_hover: true,
                                        },
                                        cx,
                                    );
                                }
                            });
                        })
                        .detach();
                    }
                } else {
                    if this.hovered_label.as_deref() == Some(label_hover.as_str()) {
                        this.hovered_label = None;
                    }
                    if matches!(
                        this.active_flyout,
                        ActiveFlyout::WindowPreview {
                            from_hover: true,
                            ..
                        }
                    ) {
                        this.schedule_preview_close(320, cx);
                    }
                }
                cx.notify();
            }))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.on_slot_click(ix, &slot_open, cx);
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    let anchor_x = (f32::from(ev.position.x)).round() as i32;
                    this.toggle_flyout(
                        ActiveFlyout::AppMenu {
                            slot_id: slot_id_menu.clone(),
                            anchor_x_logical: anchor_x,
                        },
                        cx,
                    );
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |_, _: &MouseDownEvent, _, _| {
                    if let Some(w) = slot_close.windows.first() {
                        let hwnd = w.hwnd;
                        arke_platform::spawn_thread("shell-close-win", move || close_window(hwnd));
                    }
                }),
            )
            .child(icon_el)
            // Windows 11 multi-window stack badge (shows window count subtly when >= 2 open)
            .when(is_multi, |el| {
                el.child(
                    div()
                        .absolute()
                        .top(px(2.0))
                        .right(px(2.0))
                        .min_w(px(14.0))
                        .h(px(14.0))
                        .px(px(3.0))
                        .rounded(theme::R_FULL)
                        .bg(theme::overlay())
                        .border_1()
                        .border_color(theme::line_strong())
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(9.0))
                        .font_weight(theme::FW_STRONG)
                        .text_color(theme::text())
                        .child(win_count.to_string()),
                )
            })
            .when(has_windows, |el| {
                el.child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom(px(2.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(2.0))
                        .child(
                            div()
                                .w(if active {
                                    px(16.0)
                                } else if is_multi {
                                    px(10.0)
                                } else {
                                    px(6.0)
                                })
                                .h(px(3.0))
                                .rounded(theme::R_FULL)
                                .bg(if active {
                                    theme::signal()
                                } else {
                                    theme::text_subtle()
                                }),
                        )
                        .when(is_multi, |pill| {
                            pill.child(
                                div()
                                    .w(px(4.0))
                                    .h(px(3.0))
                                    .rounded(theme::R_FULL)
                                    .bg(theme::text_subtle()),
                            )
                        }),
                )
            })
            .into_any_element()
    }

    fn render_tray_strip(&self, cx: &mut Context<Self>) -> AnyElement {
        let (visible, overflow) = self
            .tray
            .partition(&self.config.tray_order, &self.config.hidden_tray_ids);

        let icons: Vec<AnyElement> = visible
            .into_iter()
            .enumerate()
            .map(|(i, item)| {
                let owner_hwnd = item.owner_hwnd;
                let owner_pid = item.owner_pid;
                let uid = item.uid;
                let cb = item.callback_msg;
                let ver = item.version;
                let tip = if item.tooltip.is_empty() {
                    "Tray icon".to_owned()
                } else {
                    item.tooltip.clone()
                };
                let glyph: AnyElement = if let Some(cached) = self.tray_icons.get(&item.id) {
                    img(Arc::clone(&cached.image))
                        .size(px(16.0))
                        .object_fit(ObjectFit::Contain)
                        .into_any_element()
                } else {
                    art::ui_icon(Icon::Tray, px(14.0), theme::text_muted())
                };
                div()
                    .id(SharedString::from(format!("tray-vis-{i}")))
                    .key_stop()
                    .a11y(Role::Button, tip)
                    .cursor_pointer()
                    .w(px(28.0))
                    .h(px(38.0))
                    .rounded(theme::r_8())
                    .hover(|s| s.bg(theme::wash()))
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_mouse_down(MouseButton::Left, move |_, _, _| {
                        arke_platform::spawn_thread("tray-lclick", move || {
                            send_tray_click(owner_hwnd, owner_pid, uid, cb, ver, false);
                        });
                    })
                    .on_mouse_down(MouseButton::Right, move |_, _, _| {
                        arke_platform::spawn_thread("tray-rclick", move || {
                            send_tray_click(owner_hwnd, owner_pid, uid, cb, ver, true);
                        });
                    })
                    .child(glyph)
                    .into_any_element()
            })
            .collect();

        div()
            .flex()
            .items_center()
            .gap(theme::s_2())
            .when(!overflow.is_empty(), |el| {
                el.child(
                    div()
                        .id("tray-overflow-btn")
                        .key_stop()
                        .a11y(Role::Button, "Show hidden tray icons")
                        .cursor_pointer()
                        .w(px(28.0))
                        .h(px(38.0))
                        .rounded(theme::r_8())
                        .hover(|s| s.bg(theme::wash()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.toggle_flyout(ActiveFlyout::TrayOverflow, cx);
                        }))
                        .child(art::ui_icon(
                            Icon::ArrowUp,
                            theme::icon_sm(),
                            theme::text_muted(),
                        )),
                )
            })
            .children(icons)
            .into_any_element()
    }
}

impl Focusable for TaskbarView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TaskbarView {
    #[expect(
        clippy::too_many_lines,
        reason = "renders the 3 balanced Windows 11 taskbar zones with crisp Arke SVG icons"
    )]
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let slots: Vec<AnyElement> = self
            .slots
            .iter()
            .enumerate()
            .map(|(i, s)| self.render_app_slot(i, s, cx))
            .collect();

        let vol_icon = if self.system.muted || self.system.volume_pct == Some(0) {
            Icon::VolumeMuted
        } else {
            Icon::Volume
        };
        let has_ejectable = !self.system.ejectable_drives.is_empty();
        let bat_label = self.system.battery_pct.map(|b| {
            if self.system.on_ac_power {
                format!("{b}% · AC")
            } else {
                format!("{b}%")
            }
        });
        let launcher_open = self.launcher_window.is_some();

        div()
            .track_focus(&self.focus)
            .ui_font()
            .size_full()
            .flex()
            .items_center()
            .justify_between()
            .pl(theme::s_12())
            .pr(theme::s_4())
            .bg(theme::frame())
            .text_color(theme::text())
            .border_t_1()
            .border_color(theme::line())
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _: &MouseDownEvent, _, cx| {
                    this.toggle_flyout(ActiveFlyout::TaskbarMenu, cx);
                }),
            )
            // Left zone: clean & subtle (shows hovered app name quietly like a native status hint)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .when_some(self.hovered_label.clone(), |el, title| {
                        el.child(
                            div()
                                .px(theme::s_8())
                                .py(theme::s_4())
                                .rounded(theme::r_4())
                                .bg(theme::card())
                                .text_size(theme::fs_11())
                                .text_color(theme::text_muted())
                                .truncate()
                                .child(title),
                        )
                    }),
            )
            // Center zone: Start 2×2 emblem, Search icon, and centered pinned + running app icons
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_4())
                    .child(
                        div()
                            .id("tb-start-btn")
                            .key_stop()
                            .a11y(Role::Button, "Start — Open Arke App Launcher")
                            .cursor_pointer()
                            .size(px(40.0))
                            .rounded(theme::r_8())
                            .bg(if launcher_open {
                                theme::card()
                            } else {
                                theme::clear()
                            })
                            .border_1()
                            .border_color(if launcher_open {
                                theme::line()
                            } else {
                                theme::clear()
                            })
                            .hover(|s| s.bg(theme::wash()))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.toggle_launcher(cx);
                            }))
                            .child(art::start_emblem(launcher_open)),
                    )
                    .child(
                        div()
                            .id("tb-search-btn")
                            .key_stop()
                            .a11y(Role::Button, "Search apps")
                            .cursor_pointer()
                            .size(px(40.0))
                            .rounded(theme::r_8())
                            .hover(|s| s.bg(theme::wash()))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.toggle_launcher(cx);
                            }))
                            .child(art::ui_icon(
                                Icon::Search,
                                px(17.0),
                                theme::text_muted(),
                            )),
                    )
                    .children(slots),
            )
            // Right zone: Tray icons, conditional Eject, Quick Controls (SVG glyphs + scroll volume),
            // 20 px hairline divider, 2-line tabular Clock & Date, Settings icon, Show Desktop sliver
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(theme::s_2())
                    .child(self.render_tray_strip(cx))
                    .when(has_ejectable, |el| {
                        el.child(
                            div()
                                .id("tb-eject-btn")
                                .key_stop()
                                .a11y(Role::Button, "Safely Remove Hardware")
                                .cursor_pointer()
                                .w(px(28.0))
                                .h(px(38.0))
                                .rounded(theme::r_8())
                                .hover(|s| s.bg(theme::wash()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.toggle_flyout(ActiveFlyout::ControlCentre, cx);
                                }))
                                .child(art::ui_icon(
                                    Icon::Drive,
                                    theme::icon(),
                                    theme::text_muted(),
                                )),
                        )
                    })
                    .child(
                        div()
                            .id("tb-control-centre")
                            .key_stop()
                            .a11y(
                                Role::Button,
                                format!(
                                    "Quick settings — Volume {}%",
                                    self.system.volume_pct.unwrap_or(0)
                                ),
                            )
                            .cursor_pointer()
                            .h(px(38.0))
                            .px(theme::s_8())
                            .rounded(theme::r_8())
                            .bg(if self.active_flyout == ActiveFlyout::ControlCentre {
                                theme::selection()
                            } else {
                                theme::clear()
                            })
                            .hover(|s| s.bg(theme::wash()))
                            .flex()
                            .items_center()
                            .gap(theme::s_8())
                            .on_scroll(cx.listener(Self::on_volume_wheel))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.toggle_flyout(ActiveFlyout::ControlCentre, cx);
                            }))
                            .child(art::ui_icon(Icon::Globe, theme::icon(), theme::text()))
                            .child(art::ui_icon(vol_icon, theme::icon(), theme::text()))
                            .when_some(bat_label, |el, b| {
                                el.child(
                                    div()
                                        .text_size(theme::fs_11())
                                        .text_color(theme::text_muted())
                                        .child(b),
                                )
                            }),
                    )
                    // 20 px hairline vertical divider (exact RustyFiles `right.rs` separator)
                    .child(div().w(px(1.0)).h(px(20.0)).mx(theme::s_4()).bg(theme::line()))
                    .child(
                        div()
                            .id("tb-clock-btn")
                            .key_stop()
                            .a11y(Role::Button, "Clock and Calendar")
                            .cursor_pointer()
                            .h(px(38.0))
                            .px(theme::s_8())
                            .rounded(theme::r_8())
                            .bg(if self.active_flyout == ActiveFlyout::Calendar {
                                theme::selection()
                            } else {
                                theme::clear()
                            })
                            .hover(|s| s.bg(theme::wash()))
                            .flex()
                            .flex_col()
                            .items_end()
                            .justify_center()
                            .gap(px(1.0))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.toggle_flyout(ActiveFlyout::Calendar, cx);
                            }))
                            .child(
                                div()
                                    .text_size(theme::fs_12())
                                    .line_height(px(14.0))
                                    .font_weight(theme::FW_STRONG)
                                    .text_color(theme::text())
                                    .child(self.system.time_str.clone()),
                            )
                            .child(
                                div()
                                    .text_size(theme::fs_11())
                                    .line_height(px(13.0))
                                    .text_color(theme::text_muted())
                                    .child(self.system.date_str.clone()),
                            ),
                    )
                    .child(
                        div()
                            .id("shell-settings-btn")
                            .key_stop()
                            .a11y(Role::Button, "Arke Shell settings")
                            .cursor_pointer()
                            .relative()
                            .w(px(32.0))
                            .h(px(38.0))
                            .rounded(theme::r_8())
                            .bg(if self.active_flyout == ActiveFlyout::ShellSettings {
                                theme::selection()
                            } else {
                                theme::clear()
                            })
                            .hover(|s| s.bg(theme::wash()))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.toggle_flyout(ActiveFlyout::ShellSettings, cx);
                            }))
                            .child(art::ui_icon(
                                Icon::Settings,
                                theme::icon(),
                                theme::text_muted(),
                            ))
                            .when(!self.guard.is_guard_alive(), |el| {
                                el.child(
                                    div()
                                        .absolute()
                                        .top(px(7.0))
                                        .right(px(6.0))
                                        .size(px(6.0))
                                        .rounded(theme::R_FULL)
                                        .bg(theme::danger()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("tb-show-desktop")
                            .key_stop()
                            .a11y(Role::Button, "Show Desktop")
                            .cursor_pointer()
                            .w(px(6.0))
                            .h(px(36.0))
                            .ml(theme::s_2())
                            .rounded(theme::r_4())
                            .hover(|s| s.bg(theme::wash()))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, _| {
                                toggle_show_desktop(&mut this.show_desktop_minimized);
                            })),
                    ),
            )
    }
}

/// Secondary flyout window rendered right above the bottom taskbar (Control Centre, Calendar,
/// Tray Overflow, Shell Settings, Taskbar Menu, or App Context Menu).
struct FlyoutHostView {
    focus: FocusHandle,
    kind: ActiveFlyout,
    taskbar: gpui::Entity<TaskbarView>,
}

impl FlyoutHostView {
    fn new(
        kind: ActiveFlyout,
        generation: u64,
        dismiss_on_blur: bool,
        taskbar: gpui::Entity<TaskbarView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&taskbar, |_, _, cx| cx.notify()).detach();
        if dismiss_on_blur {
            let tb_blur = taskbar.clone();
            cx.observe_window_activation(window, move |_this, window, cx| {
                if !window.is_window_active() {
                    let tb = tb_blur.clone();
                    cx.spawn(async move |_, cx| {
                        tb.update(cx, |tb, cx| {
                            if tb.flyout_gen == generation {
                                tb.close_flyout(cx);
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
            })
            .detach();
        }
        Self {
            focus: cx.focus_handle(),
            kind,
            taskbar,
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" {
            let tb = self.taskbar.clone();
            cx.spawn(async move |_, cx| {
                tb.update(cx, |tb, cx| {
                    tb.close_flyout(cx);
                    cx.notify();
                });
            })
            .detach();
        }
    }
}

impl Focusable for FlyoutHostView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for FlyoutHostView {
    #[expect(
        clippy::too_many_lines,
        reason = "renders the compact Arke-styled taskbar flyouts and context menus"
    )]
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tb_ref = self.taskbar.read(cx);
        let body: AnyElement =
            match &self.kind {
                ActiveFlyout::ControlCentre => {
                    let vol = tb_ref.system.volume_pct.unwrap_or(50);
                    let muted = tb_ref.system.muted;
                    let drives = tb_ref.system.ejectable_drives.clone();
                    let toast = tb_ref.status_toast.clone();
                    let tb_ent = self.taskbar.clone();
                    let tb_mute = tb_ent.clone();
                    let tb_bar = tb_ent.clone();
                    let fill_pct = if muted { 0.0 } else { f32::from(vol) / 100.0 };
                    let bar_w = 224.0_f32;
                    let filled_w = (bar_w * fill_pct).clamp(0.0, bar_w);

                    let vol_icon = if muted || vol == 0 {
                        Icon::VolumeMuted
                    } else {
                        Icon::Volume
                    };

                    let eject_rows: Vec<AnyElement> = if drives.is_empty() {
                        vec![
                            div()
                                .text_size(theme::fs_12())
                                .text_color(theme::text_subtle())
                                .child("No removable drives connected.")
                                .into_any_element(),
                        ]
                    } else {
                        drives
                            .into_iter()
                            .enumerate()
                            .map(|(i, (path, label))| {
                                let tb = tb_ent.clone();
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(theme::s_8())
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(theme::s_8())
                                            .min_w_0()
                                            .child(art::ui_icon(
                                                Icon::Drive,
                                                theme::icon(),
                                                theme::text_muted(),
                                            ))
                                            .child(
                                                div()
                                                    .text_size(theme::fs_12())
                                                    .text_color(theme::text())
                                                    .truncate()
                                                    .child(label),
                                            ),
                                    )
                                    .child(
                                        Button::new(
                                            SharedString::from(format!("eject-{i}")),
                                            "Eject",
                                        )
                                        .variant(ButtonVariant::Subtle)
                                        .size(ButtonSize::Small)
                                        .key_stop()
                                        .on_click(
                                            move |_: &ClickEvent, _, cx| {
                                                let (tx, rx) = flume::bounded(1);
                                                eject_drive_async(path.clone(), tx);
                                                let tb2 = tb.clone();
                                                cx.spawn(async move |cx| {
                                                    if let Ok(res) = rx.recv_async().await {
                                                        tb2.update(cx, |this, cx| {
                                                            this.status_toast = Some(match res {
                                                                Ok(s) | Err(s) => s,
                                                            });
                                                            cx.notify();
                                                        });
                                                    }
                                                })
                                                .detach();
                                            },
                                        ),
                                    )
                                    .into_any_element()
                            })
                            .collect()
                    };

                    div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_12())
                    .child(
                        div()
                            .text_size(theme::fs_13())
                            .font_weight(theme::FW_STRONG)
                            .text_color(theme::text_muted())
                            .child("Sound & Devices"),
                    )
                    // Continuous horizontal Windows 11 volume slider bar
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::s_8())
                            .child(
                                div()
                                    .id("cc-mute-btn")
                                    .key_stop()
                                    .a11y(Role::Button, if muted { "Unmute" } else { "Mute" })
                                    .cursor_pointer()
                                    .size(px(30.0))
                                    .rounded(theme::r_8())
                                    .hover(|s| s.bg(theme::wash()))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_click(move |_: &ClickEvent, _, cx| {
                                        let next = !muted;
                                        toggle_master_mute_async(next);
                                        tb_mute.update(cx, |this, cx| {
                                            this.system.muted = next;
                                            cx.notify();
                                        });
                                    })
                                    .child(art::ui_icon(vol_icon, theme::icon(), theme::text())),
                            )
                            .child(
                                div()
                                    .id("cc-vol-slider")
                                    .cursor_pointer()
                                    .relative()
                                    .w(px(bar_w))
                                    .h(px(26.0))
                                    .flex()
                                    .items_center()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        move |ev: &MouseDownEvent, _, cx| {
                                            // Map click x inside flyout (padding 16 + mute 30 + gap 8 = 54)
                                            let rel =
                                                ((f32::from(ev.position.x) - 54.0) / bar_w)
                                                    .clamp(0.0, 1.0);
                                            let pct = (rel * 100.0).round() as u8;
                                            set_master_volume_async(pct);
                                            tb_bar.update(cx, |this, cx| {
                                                this.system.volume_pct = Some(pct);
                                                this.system.muted = pct == 0;
                                                cx.notify();
                                            });
                                        },
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .h(px(4.0))
                                            .rounded(theme::R_FULL)
                                            .bg(theme::wash_strong()),
                                    )
                                    .child(
                                        div()
                                            .absolute()
                                            .left_0()
                                            .w(px(filled_w))
                                            .h(px(4.0))
                                            .rounded(theme::R_FULL)
                                            .bg(theme::signal()),
                                    )
                                    .child(
                                        div()
                                            .absolute()
                                            .left(px((filled_w - 7.0).clamp(0.0, bar_w - 14.0)))
                                            .size(px(14.0))
                                            .rounded(theme::R_FULL)
                                            .bg(theme::signal())
                                            .border_2()
                                            .border_color(theme::overlay()),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(32.0))
                                    .text_right()
                                    .text_size(theme::fs_12())
                                    .text_color(theme::text_muted())
                                    .child(if muted { "0%".to_owned() } else { format!("{vol}%") }),
                            ),
                    )
                    .child(
                        div()
                            .pt(theme::s_12())
                            .border_t_1()
                            .border_color(theme::line())
                            .flex()
                            .flex_col()
                            .gap(theme::s_8())
                            .child(
                                div()
                                    .text_size(theme::fs_12())
                                    .font_weight(theme::FW_STRONG)
                                    .text_color(theme::text_muted())
                                    .child("Safely Remove Hardware"),
                            )
                            .children(eject_rows),
                    )
                    .when_some(toast, |el, msg| {
                        el.child(
                            div()
                                .text_size(theme::fs_11())
                                .text_color(theme::text_subtle())
                                .child(msg),
                        )
                    })
                    .into_any_element()
                }
                ActiveFlyout::Calendar => {
                    let cal = calendar_month_with_offset(tb_ref.calendar_month_offset);
                    let month_offset = tb_ref.calendar_month_offset;
                    let tb_prev = self.taskbar.clone();
                    let tb_next = self.taskbar.clone();
                    let tb_today = self.taskbar.clone();
                    let headers = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"]
                        .into_iter()
                        .map(|d| {
                            div()
                                .w(px(38.0))
                                .text_center()
                                .text_size(theme::fs_11())
                                .font_weight(theme::FW_STRONG)
                                .text_color(theme::text_subtle())
                                .child(d)
                        });
                    let mut cells: Vec<AnyElement> = (0..cal.leading_blanks)
                        .map(|_| div().w(px(38.0)).h(px(32.0)).into_any_element())
                        .collect();
                    for day in 1..=cal.days_in_month {
                        let is_today = day == cal.today_day;
                        cells.push(
                            div()
                                .w(px(38.0))
                                .h(px(32.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    div()
                                        .size(px(28.0))
                                        .rounded(theme::R_FULL)
                                        .bg(if is_today {
                                            theme::signal()
                                        } else {
                                            theme::clear()
                                        })
                                        .text_color(if is_today {
                                            theme::on_signal()
                                        } else {
                                            theme::text()
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(theme::fs_12())
                                        .font_weight(if is_today {
                                            theme::FW_STRONG
                                        } else {
                                            gpui::FontWeight::NORMAL
                                        })
                                        .child(day.to_string()),
                                )
                                .into_any_element(),
                        );
                    }

                    div()
                        .flex()
                        .flex_col()
                        .gap(theme::s_8())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(theme::s_8())
                                .child(
                                    div()
                                        .text_size(theme::fs_15())
                                        .font_weight(theme::FW_STRONG)
                                        .child(cal.heading),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(theme::s_4())
                                        .when(month_offset != 0, |el| {
                                            el.child(
                                                div()
                                                    .id("cal-today-btn")
                                                    .key_stop()
                                                    .a11y(Role::Button, "Jump to current month")
                                                    .cursor_pointer()
                                                    .h(px(24.0))
                                                    .px(theme::s_6())
                                                    .rounded(theme::r_4())
                                                    .bg(theme::card())
                                                    .border_1()
                                                    .border_color(theme::line())
                                                    .hover(|s| s.bg(theme::wash()))
                                                    .flex()
                                                    .items_center()
                                                    .text_size(theme::fs_11())
                                                    .text_color(theme::text())
                                                    .on_click(move |_: &ClickEvent, _, cx| {
                                                        tb_today.update(cx, |tb, cx| {
                                                            tb.calendar_month_offset = 0;
                                                            cx.notify();
                                                        });
                                                    })
                                                    .child("Today"),
                                            )
                                        })
                                        .child(
                                            div()
                                                .id("cal-prev-btn")
                                                .key_stop()
                                                .a11y(Role::Button, "Previous month")
                                                .cursor_pointer()
                                                .size(px(24.0))
                                                .rounded(theme::r_4())
                                                .hover(|s| s.bg(theme::wash()))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .on_click(move |_: &ClickEvent, _, cx| {
                                                    tb_prev.update(cx, |tb, cx| {
                                                        tb.calendar_month_offset = tb
                                                            .calendar_month_offset
                                                            .saturating_sub(1);
                                                        cx.notify();
                                                    });
                                                })
                                                .child(art::ui_icon(
                                                    Icon::ArrowLeft,
                                                    px(12.0),
                                                    theme::text_muted(),
                                                )),
                                        )
                                        .child(
                                            div()
                                                .id("cal-next-btn")
                                                .key_stop()
                                                .a11y(Role::Button, "Next month")
                                                .cursor_pointer()
                                                .size(px(24.0))
                                                .rounded(theme::r_4())
                                                .hover(|s| s.bg(theme::wash()))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .on_click(move |_: &ClickEvent, _, cx| {
                                                    tb_next.update(cx, |tb, cx| {
                                                        tb.calendar_month_offset = tb
                                                            .calendar_month_offset
                                                            .saturating_add(1);
                                                        cx.notify();
                                                    });
                                                })
                                                .child(art::ui_icon(
                                                    Icon::ArrowRight,
                                                    px(12.0),
                                                    theme::text_muted(),
                                                )),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .text_size(theme::fs_12())
                                .text_color(theme::text_muted())
                                .pb(theme::s_8())
                                .border_b_1()
                                .border_color(theme::line())
                                .child(tb_ref.system.full_date.clone()),
                        )
                        .child(div().flex().items_center().gap(px(2.0)).children(headers))
                        .child(div().flex().flex_wrap().gap(px(2.0)).children(cells))
                        .into_any_element()
                }
                ActiveFlyout::TrayOverflow => {
                    let (_, overflow) = tb_ref
                        .tray
                        .partition(&tb_ref.config.tray_order, &tb_ref.config.hidden_tray_ids);
                    let items: Vec<AnyElement> = overflow
                        .into_iter()
                        .enumerate()
                        .map(|(i, item)| {
                            let owner_hwnd = item.owner_hwnd;
                            let owner_pid = item.owner_pid;
                            let uid = item.uid;
                            let cb = item.callback_msg;
                            let ver = item.version;
                            let label = if item.tooltip.is_empty() {
                                item.id.clone()
                            } else {
                                item.tooltip.clone()
                            };
                            div()
                                .id(SharedString::from(format!("tray-ovf-{i}")))
                                .key_stop()
                                .a11y(Role::Button, label.clone())
                                .cursor_pointer()
                                .h(theme::h_ctl_md())
                                .px(theme::s_8())
                                .rounded(theme::r_8())
                                .hover(|s| s.bg(theme::wash()))
                                .flex()
                                .items_center()
                                .text_size(theme::fs_12())
                                .on_mouse_down(MouseButton::Left, move |_, _, _| {
                                    arke_platform::spawn_thread("tray-ovf-lclick", move || {
                                        send_tray_click(owner_hwnd, owner_pid, uid, cb, ver, false);
                                    });
                                })
                                .on_mouse_down(MouseButton::Right, move |_, _, _| {
                                    arke_platform::spawn_thread("tray-ovf-rclick", move || {
                                        send_tray_click(owner_hwnd, owner_pid, uid, cb, ver, true);
                                    });
                                })
                                .child(label)
                                .into_any_element()
                        })
                        .collect();

                    div()
                        .flex()
                        .flex_col()
                        .gap(theme::s_6())
                        .child(
                            div()
                                .text_size(theme::fs_12())
                                .font_weight(theme::FW_STRONG)
                                .text_color(theme::text_muted())
                                .child("Hidden tray icons"),
                        )
                        .children(items)
                        .into_any_element()
                }
                ActiveFlyout::TaskbarMenu => {
                    let tb1 = self.taskbar.clone();
                    let tb2 = self.taskbar.clone();
                    let tb3 = self.taskbar.clone();
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme::s_2())
                        .child(flyout_menu_item(
                            "tm-taskmgr",
                            Icon::Bolt,
                            "Task Manager",
                            false,
                            move |_, _, cx| {
                                launch_target_async("taskmgr.exe".to_owned(), String::new(), false);
                                tb1.update(cx, TaskbarView::close_flyout);
                            },
                        ))
                        .child(flyout_menu_item(
                            "tm-settings",
                            Icon::Settings,
                            "Arke Shell settings",
                            false,
                            move |_, _, cx| {
                                tb2.update(cx, |this, cx| {
                                    this.toggle_flyout(ActiveFlyout::ShellSettings, cx);
                                });
                            },
                        ))
                        .child(flyout_menu_item(
                            "tm-restore",
                            Icon::Restore,
                            "Restore Explorer taskbar",
                            false,
                            move |_, _, cx| {
                                tb3.update(cx, |this, cx| {
                                    this.toggle_hide_explorer_taskbar(false, cx);
                                    this.close_flyout(cx);
                                });
                            },
                        ))
                        .child(div().h(px(1.0)).my(theme::s_4()).bg(theme::line()))
                        .child(flyout_menu_item(
                            "tm-exit",
                            Icon::Close,
                            "Exit Arke Shell",
                            true,
                            |_, _, cx| {
                                cx.quit();
                            },
                        ))
                        .into_any_element()
                }
                ActiveFlyout::AppMenu { slot_id, .. } => {
                    let slot = tb_ref.slots.iter().find(|s| s.id == *slot_id).cloned();
                    let tb_pin = self.taskbar.clone();
                    let tb_open = self.taskbar.clone();
                    let tb_close = self.taskbar.clone();
                    if let Some(slot) = slot {
                        let pin_label = if slot.pinned {
                            "Unpin from taskbar"
                        } else {
                            "Pin to taskbar"
                        };
                        let id_pin = slot.id.clone();
                        let target_new = slot.target.clone();
                        let args_new = slot.args.clone();
                        let first_hwnd = slot.windows.first().map(|w| w.hwnd);

                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::s_2())
                            .child(
                                div()
                                    .px(theme::s_8())
                                    .py(theme::s_4())
                                    .text_size(theme::fs_12())
                                    .font_weight(theme::FW_STRONG)
                                    .text_color(theme::text_muted())
                                    .truncate()
                                    .child(slot.label),
                            )
                            .child(div().h(px(1.0)).mb(theme::s_2()).bg(theme::line()))
                            .when(!target_new.is_empty(), |el| {
                                el.child(flyout_menu_item(
                                    "am-open",
                                    Icon::External,
                                    "Open new window",
                                    false,
                                    move |_, _, cx| {
                                        launch_target_async(
                                            target_new.clone(),
                                            args_new.clone(),
                                            false,
                                        );
                                        tb_open.update(cx, TaskbarView::close_flyout);
                                    },
                                ))
                            })
                            .child(flyout_menu_item(
                                "am-pin",
                                Icon::Pin,
                                pin_label,
                                false,
                                move |_, _, cx| {
                                    tb_pin.update(cx, |this, cx| {
                                        this.toggle_pin_by_id(&id_pin, cx);
                                        this.close_flyout(cx);
                                    });
                                },
                            ))
                            .when_some(first_hwnd, |el, hwnd| {
                                el.child(flyout_menu_item(
                                    "am-close",
                                    Icon::Close,
                                    "Close window",
                                    true,
                                    move |_, _, cx| {
                                        arke_platform::spawn_thread("shell-ctx-close", move || {
                                            close_window(hwnd);
                                        });
                                        tb_close.update(cx, TaskbarView::close_flyout);
                                    },
                                ))
                            })
                            .into_any_element()
                    } else {
                        div().into_any_element()
                    }
                }
                ActiveFlyout::ShellSettings => {
                    let hide_tb = tb_ref.config.hide_windows_taskbar;
                    let win_key = tb_ref.config.enable_win_key;
                    let desktop_cover = tb_ref.config.enable_desktop_cover;
                    let guard_ok = tb_ref.guard.is_guard_alive();
                    let toast = tb_ref.status_toast.clone();
                    let tb1 = self.taskbar.clone();
                    let tb2 = self.taskbar.clone();
                    let tb3 = self.taskbar.clone();
                    let tb4 = self.taskbar.clone();
                    let tb5 = self.taskbar.clone();

                    div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_12())
                    .child(
                        div()
                            .text_size(theme::fs_14())
                            .font_weight(theme::FW_STRONG)
                            .child("Arke Shell Settings"),
                    )
                    .child(
                        div()
                            .text_size(theme::fs_11())
                            .text_color(if guard_ok {
                                theme::text_subtle()
                            } else {
                                theme::danger()
                            })
                            .child(if guard_ok {
                                "Watchdog active (Ctrl+Alt+Shift+Esc restores Explorer anytime)."
                            } else {
                                "Watchdog offline — taskbar hiding is locked off for safety."
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_size(theme::fs_13()).child("Hide Windows taskbar"))
                            .child(
                                Switch::new("sw-hide-tb", hide_tb)
                                    .label("Hide Windows taskbar")
                                    .on_toggle(move |next, _, cx| {
                                        tb1.update(cx, |this, cx| {
                                            this.toggle_hide_explorer_taskbar(next, cx);
                                        });
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_size(theme::fs_13()).child("Win key opens Launcher"))
                            .child(
                                Switch::new("sw-win-key", win_key)
                                    .label("Win key opens Launcher")
                                    .on_toggle(move |next, _, cx| {
                                        tb2.update(cx, |this, cx| {
                                            this.toggle_win_key(next, cx);
                                        });
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_size(theme::fs_13()).child("Desktop Cover & icons"))
                            .child(
                                Switch::new("sw-desktop-cover", desktop_cover)
                                    .label("Desktop Cover & icons")
                                    .on_toggle(move |next, _, cx| {
                                        tb4.update(cx, |this, cx| {
                                            this.toggle_desktop_cover(next, cx);
                                        });
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_size(theme::fs_13()).child("Explorer-less Shell"))
                            .child(
                                Button::new("btn-shell-mode", "Configure…")
                                    .variant(ButtonVariant::Subtle)
                                    .size(ButtonSize::Small)
                                    .key_stop()
                                    .on_click(move |_: &ClickEvent, _, cx| {
                                        tb5.update(cx, TaskbarView::open_shell_switch_modal);
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .pt(theme::s_8())
                            .border_t_1()
                            .border_color(theme::line())
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(theme::s_8())
                            .child(
                                Button::new("btn-restore-explorer", "Restore Explorer")
                                    .variant(ButtonVariant::Subtle)
                                    .size(ButtonSize::Small)
                                    .key_stop()
                                    .on_click(move |_: &ClickEvent, _, cx| {
                                        tb3.update(cx, |this, cx| {
                                            this.toggle_hide_explorer_taskbar(false, cx);
                                        });
                                    }),
                            )
                            .child(
                                Button::new("btn-quit-shell", "Exit Arke Shell")
                                    .variant(ButtonVariant::Danger)
                                    .size(ButtonSize::Small)
                                    .key_stop()
                                    .on_click(|_: &ClickEvent, _, cx| cx.quit()),
                            ),
                    )
                    .when_some(toast, |el, msg| {
                        el.child(
                            div()
                                .text_size(theme::fs_11())
                                .text_color(theme::text_subtle())
                                .child(msg),
                        )
                    })
                    .into_any_element()
                }
                ActiveFlyout::WindowPreview { slot_id, .. } => {
                    let slot_opt = tb_ref.slots.iter().find(|s| s.id == *slot_id).cloned();
                    let icon_img = tb_ref.app_icons.get(slot_id).map(|c| Arc::clone(&c.image));
                    let cards: Vec<AnyElement> = if let Some(slot) = slot_opt {
                        slot.windows
                            .iter()
                            .take(5)
                            .enumerate()
                            .map(|(i, win)| {
                                let hwnd = win.hwnd;
                                let title = if win.title.is_empty() {
                                    slot.label.clone()
                                } else {
                                    win.title.clone()
                                };
                                let minimized = win.minimized;
                                let is_active = win.active;
                                let thumb = tb_ref.preview_thumbs.get(&hwnd).cloned();
                                let small_icon: AnyElement = if let Some(ref ic) = icon_img {
                                    img(Arc::clone(ic))
                                        .size(px(16.0))
                                        .object_fit(ObjectFit::Contain)
                                        .into_any_element()
                                } else {
                                    art::ui_icon(Icon::WindowStart, px(14.0), theme::text_muted())
                                };
                                let fallback_icon: AnyElement = if let Some(ref ic) = icon_img {
                                    img(Arc::clone(ic))
                                        .size(px(36.0))
                                        .object_fit(ObjectFit::Contain)
                                        .into_any_element()
                                } else {
                                    art::ui_icon(Icon::WindowStart, px(32.0), theme::text_muted())
                                };
                                let tb_activate = self.taskbar.clone();
                                let tb_close_win = self.taskbar.clone();
                                div()
                                    .id(SharedString::from(format!("win-prev-{i}")))
                                    .key_stop()
                                    .a11y(Role::Button, format!("Switch to {title}"))
                                    .cursor_pointer()
                                    .w(px(216.0))
                                    .h(px(154.0))
                                    .p(theme::s_8())
                                    .rounded(theme::r_8())
                                    .bg(if is_active {
                                        theme::card()
                                    } else {
                                        theme::clear()
                                    })
                                    .border_1()
                                    .border_color(if is_active {
                                        theme::line_strong()
                                    } else {
                                        theme::line()
                                    })
                                    .hover(|s| s.bg(theme::wash()))
                                    .flex()
                                    .flex_col()
                                    .gap(theme::s_6())
                                    .on_click(move |_: &ClickEvent, _, cx| {
                                        arke_platform::spawn_thread("shell-win-focus", move || {
                                            activate_window(hwnd);
                                        });
                                        tb_activate.update(cx, |tb, cx| {
                                            tb.close_flyout(cx);
                                            cx.notify();
                                        });
                                    })
                                    .child(
                                        div()
                                            .h(px(22.0))
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap(theme::s_6())
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap(theme::s_6())
                                                    .min_w_0()
                                                    .flex_1()
                                                    .child(small_icon)
                                                    .child(
                                                        div()
                                                            .text_size(theme::fs_11())
                                                            .font_weight(if is_active {
                                                                theme::FW_STRONG
                                                            } else {
                                                                gpui::FontWeight::NORMAL
                                                            })
                                                            .text_color(theme::text())
                                                            .truncate()
                                                            .child(title),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "win-prev-close-{i}"
                                                    )))
                                                    .key_stop()
                                                    .a11y(Role::Button, "Close window")
                                                    .cursor_pointer()
                                                    .size(px(22.0))
                                                    .rounded(theme::r_4())
                                                    .hover(|s| s.bg(theme::danger()))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        move |_, _, cx| {
                                                            cx.stop_propagation();
                                                            arke_platform::spawn_thread(
                                                                "shell-prev-close",
                                                                move || close_window(hwnd),
                                                            );
                                                            tb_close_win.update(cx, |tb, cx| {
                                                                tb.close_flyout(cx);
                                                                cx.notify();
                                                            });
                                                        },
                                                    )
                                                    .child(art::ui_icon(
                                                        Icon::Close,
                                                        px(11.0),
                                                        theme::text_muted(),
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .w_full()
                                            .rounded(theme::r_4())
                                            .bg(theme::frame())
                                            .border_1()
                                            .border_color(theme::line())
                                            .overflow_hidden()
                                            .flex()
                                            .flex_col()
                                            .items_center()
                                            .justify_center()
                                            .gap(theme::s_4())
                                            .child(if let Some(t) = thumb {
                                                img(t)
                                                    .size_full()
                                                    .object_fit(ObjectFit::Contain)
                                                    .into_any_element()
                                            } else {
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .items_center()
                                                    .justify_center()
                                                    .gap(theme::s_4())
                                                    .child(fallback_icon)
                                                    .child(
                                                        div()
                                                            .text_size(theme::fs_11())
                                                            .text_color(theme::text_subtle())
                                                            .child(if minimized {
                                                                "Minimized"
                                                            } else {
                                                                "Loading preview…"
                                                            }),
                                                    )
                                                    .into_any_element()
                                            }),
                                    )
                                    .into_any_element()
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };

                    div()
                        .flex()
                        .items_center()
                        .gap(theme::s_8())
                        .children(cards)
                        .into_any_element()
                }
                ActiveFlyout::None => div().into_any_element(),
            };

        let compact_pad = matches!(
            self.kind,
            ActiveFlyout::TaskbarMenu
                | ActiveFlyout::AppMenu { .. }
                | ActiveFlyout::WindowPreview { .. }
        );
        let is_hover_preview = matches!(
            self.kind,
            ActiveFlyout::WindowPreview {
                from_hover: true,
                ..
            }
        );
        let tb_hover = self.taskbar.clone();
        div()
            .id("flyout-root")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .ui_font()
            .size_full()
            .p(px(LAUNCHER_SHADOW_PAD))
            .bg(theme::clear())
            .child(
                div()
                    .id("flyout-card")
                    .size_full()
                    .p(if compact_pad {
                        theme::s_8()
                    } else {
                        theme::s_16()
                    })
                    .bg(theme::overlay())
                    .text_color(theme::text())
                    .border_1()
                    .border_color(theme::line())
                    .rounded(theme::r_12())
                    .shadow(theme::elev_menu())
                    .when(is_hover_preview, |el| {
                        el.on_hover(move |hovered: &bool, _, cx| {
                            tb_hover.update(cx, |tb, cx| {
                                tb.preview_hovered = *hovered;
                                if *hovered {
                                    tb.preview_close_gen = tb.preview_close_gen.wrapping_add(1);
                                } else {
                                    tb.schedule_preview_close(260, cx);
                                }
                            });
                        })
                    })
                    .child(body),
            )
    }
}

fn flyout_menu_item(
    id: &'static str,
    icon: Icon,
    label: &'static str,
    danger: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let fg = if danger {
        theme::danger()
    } else {
        theme::text()
    };
    div()
        .id(id)
        .key_stop()
        .a11y(Role::Button, label)
        .cursor_pointer()
        .h(theme::h_ctl_md())
        .px(theme::s_8())
        .rounded(theme::r_8())
        .hover(|s| s.bg(theme::wash()))
        .flex()
        .items_center()
        .gap(theme::s_8())
        .text_size(theme::fs_13())
        .text_color(fg)
        .on_click(on_click)
        .child(art::ui_icon(
            icon,
            theme::icon(),
            if danger {
                theme::danger()
            } else {
                theme::text_muted()
            },
        ))
        .child(label)
        .into_any_element()
}

fn popup_window_options(
    title: &'static str,
    left: f32,
    top: f32,
    width: f32,
    height: f32,
) -> WindowOptions {
    popup_window_options_focus(title, left, top, width, height, true)
}

fn popup_window_options_focus(
    title: &'static str,
    left: f32,
    top: f32,
    width: f32,
    height: f32,
    focus: bool,
) -> WindowOptions {
    let pad = LAUNCHER_SHADOW_PAD;
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px((left - pad).max(0.0)), px((top - pad).max(0.0))),
            size(px(width + pad * 2.0), px(height + pad * 2.0)),
        ))),
        titlebar: Some(gpui::TitlebarOptions {
            title: Some(SharedString::from(title)),
            appears_transparent: true,
            ..Default::default()
        }),
        focus,
        kind: gpui::WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: gpui::WindowBackgroundAppearance::Transparent,
        ..Default::default()
    }
}

fn drop_render_image(image: Arc<RenderImage>, cx: &mut Context<TaskbarView>) {
    cx.defer(move |cx| cx.drop_image(image, None));
}

fn rgba_bytes_to_render_image(width: u32, height: u32, rgba: &[u8]) -> Option<Arc<RenderImage>> {
    let mut bgra = rgba.to_vec();
    for p in bgra.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    let buf = RgbaImage::from_raw(width, height, bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buf)])))
}

fn bitmap_to_render_image(bmp: &AppIconBitmap) -> Option<Arc<RenderImage>> {
    rgba_bytes_to_render_image(bmp.width, bmp.height, &bmp.rgba)
}

fn tray_frame_to_render_image(frame: &TrayIconFrame) -> Option<Arc<RenderImage>> {
    rgba_bytes_to_render_image(frame.width, frame.height, &frame.rgba)
}

/// Launches the interactive GPUI Windows 11-style bottom taskbar host with Arke's real SVG asset
/// bundle and Windows' live light/dark theme + accent color.
pub(crate) fn run_shell_ui(opts: HostOptions) {
    let dark_mode = art::sync_system_theme();
    let guard = Arc::new(GuardBridge::start(opts.mode));
    let cfg = config::load();
    let dpi_scale = primary_monitor_scale();

    #[cfg(windows)]
    let monitors = arke_shellguard::win::taskbar::monitor_work_areas();
    #[cfg(not(windows))]
    let monitors: Vec<arke_shellguard::tbwork::MonitorWorkArea> = Vec::new();

    let primary_bounds = monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| monitors.first())
        .map_or(
            Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            |m| m.bounds,
        );
    let device_bar_h = (cfg.taskbar_height_px as f32 * dpi_scale).round() as i32;
    let bar_rect = tbwork::bottom_taskbar_rect(primary_bounds, device_bar_h);
    let ready_event = opts.ready_event.clone();

    gpui_platform::application()
        .with_assets(arke_ui::assets::Assets)
        .run(move |cx: &mut App| {
            let bounds = Bounds::new(
                point(
                    px(bar_rect.left as f32 / dpi_scale),
                    px(bar_rect.top as f32 / dpi_scale),
                ),
                size(
                    px(bar_rect.width() as f32 / dpi_scale),
                    px(bar_rect.height() as f32 / dpi_scale),
                ),
            );
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(SharedString::from(TASKBAR_TITLE)),
                    appears_transparent: true,
                    ..Default::default()
                }),
                focus: false,
                kind: gpui::WindowKind::PopUp,
                is_movable: false,
                is_resizable: false,
                is_minimizable: false,
                ..Default::default()
            };
            let guard_clone = Arc::clone(&guard);
            let opts_clone = opts.clone();
            let _ = cx.open_window(options, move |_window, cx| {
                cx.new(|cx| {
                    TaskbarView::new(&opts_clone, guard_clone, primary_bounds, dpi_scale, cx)
                })
            });

            // Apply borderless topmost toolwindow styles + exact monitor-edge geometry once the
            // HWND is realized, then signal `--ready-event` if started by `arke-shellguard --shell`.
            let ready_clone = ready_event.clone();
            arke_platform::spawn_thread("shell-tb-pin", move || {
                for _ in 0..40 {
                    if let Some(hwnd) = find_own_window_by_title(TASKBAR_TITLE) {
                        style_and_position_taskbar_window(hwnd, bar_rect, dark_mode);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(12));
                }
                if let Some(ev) = ready_clone {
                    crate::host::signal_shell_ready_event(&ev);
                }
            });
        });
}
