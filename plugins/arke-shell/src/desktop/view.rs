//! GPUI Desktop Cover view: full-bleed wallpaper (with explicit VRAM `drop_image` cleanup),
//! Windows 11 / RustyFiles `80×98` icon grid using Arke's real pastel `48×48` artwork
//! (`PlaceArt::ThisPc`, `PlaceArt::RecycleBin`, layered golden folders, `file_art`, and real
//! high-DPI `.lnk`/`.exe` icons), drag-to-cell positioning, marquee selection, `F2` inline rename,
//! and Arke-styled context menu.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use arke_ui::a11y::A11yExt as _;
use arke_ui::assets::Icon;
use arke_ui::keynav::KeyStop as _;
use arke_ui::place_art::PlaceArt;
use arke_ui::theme::{self, UiFont as _};
use gpui::{
    AnyElement, App, AppContext as _, Bounds, ClickEvent, Context, FocusHandle, Focusable,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit,
    RenderImage, Role, SharedString, Window, WindowBounds, WindowHandle, WindowOptions, div, img,
    point, prelude::*, px, size,
};
use image::RgbaImage;

use crate::art;
use crate::desktop::cover::{attach_desktop_cover, cover_rect_for_monitor};
use crate::desktop::grid::{
    self, CELL_H, CELL_W, DesktopLayout, GridCell, GridMetrics, items_in_marquee,
};
use crate::desktop::items::{
    DesktopItem, DesktopItemKind, create_new_desktop_folder, load_desktop_items, open_desktop_item,
    recycle_desktop_items, rename_desktop_item, user_desktop_dir,
};
use crate::desktop::wallpaper::{
    LoadedWallpaper, current_wallpaper_path, load_wallpaper_from_path,
};
use crate::taskbar::windows::{
    find_own_window_by_title, load_file_icon_bitmap, primary_monitor_scale,
};

const DESKTOP_WINDOW_PREFIX: &str = "Arke Desktop Cover";

/// Interactive Desktop Cover surface attached to one display monitor.
pub(crate) struct DesktopView {
    focus: FocusHandle,
    is_primary: bool,
    surface_w: f32,
    surface_h: f32,
    taskbar_height_px: f32,
    wallpaper: Option<LoadedWallpaper>,
    wallpaper_path: Option<PathBuf>,
    items: Vec<DesktopItem>,
    exe_icons: HashMap<String, Arc<RenderImage>>,
    layout: DesktopLayout,
    placed: BTreeMap<String, GridCell>,
    selected: BTreeSet<String>,
    dragging_item: Option<String>,
    marquee: Option<((f32, f32), (f32, f32))>,
    renaming: Option<(String, String)>,
    context_menu: Option<(f32, f32, Option<String>)>,
    status_error: Option<String>,
}

impl DesktopView {
    fn new(
        is_primary: bool,
        logical_w: f32,
        logical_h: f32,
        taskbar_height_px: i32,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            focus: cx.focus_handle(),
            is_primary,
            surface_w: logical_w,
            surface_h: logical_h,
            taskbar_height_px: taskbar_height_px as f32,
            wallpaper: None,
            wallpaper_path: None,
            items: Vec::new(),
            exe_icons: HashMap::new(),
            layout: DesktopLayout::default(),
            placed: BTreeMap::new(),
            selected: BTreeSet::new(),
            dragging_item: None,
            marquee: None,
            renaming: None,
            context_menu: None,
            status_error: None,
        };
        view.reload_wallpaper(cx);
        if is_primary {
            Self::reload_items(cx);
        }
        view
    }

    fn metrics(&self) -> GridMetrics {
        GridMetrics::from_surface(self.surface_w, self.surface_h, self.taskbar_height_px)
    }

    fn recompute_grid(&mut self) {
        let ids: Vec<String> = self.items.iter().map(|i| i.id.clone()).collect();
        self.placed = self.layout.resolve(&ids, self.metrics());
    }

    fn reload_wallpaper(&mut self, cx: &mut Context<Self>) {
        let known = self.wallpaper_path.clone();
        let (tx, rx) = flume::bounded(1);
        arke_platform::spawn_thread("shell-wallpaper", move || {
            let path = current_wallpaper_path();
            if path == known {
                let _ = tx.send(None);
                return;
            }
            let loaded = path.as_deref().and_then(load_wallpaper_from_path);
            let _ = tx.send(Some((path, loaded)));
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Some((path, loaded))) = rx.recv_async().await {
                let _ = this.update(cx, |this, cx| {
                    this.wallpaper_path = path;
                    if let Some(old) = std::mem::replace(&mut this.wallpaper, loaded) {
                        let old_img: Arc<RenderImage> = old.image;
                        cx.defer(move |cx| cx.drop_image(old_img, None));
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn reload_items(cx: &mut Context<Self>) {
        let (tx, rx) = flume::bounded(1);
        arke_platform::spawn_thread("shell-desktop-scan", move || {
            let items = load_desktop_items();
            let layout = grid::load();
            // Load crisp 64×64 shell icons for `.lnk` / `.exe` / `.ico` shortcuts off UI thread.
            let mut exe_bmps = Vec::new();
            for item in &items {
                if item.kind == DesktopItemKind::File
                    && let Some(path) = &item.path
                    && path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                        e.eq_ignore_ascii_case("lnk")
                            || e.eq_ignore_ascii_case("exe")
                            || e.eq_ignore_ascii_case("ico")
                    })
                    && let Some(bmp) = load_file_icon_bitmap(path, 64)
                {
                    exe_bmps.push((item.id.clone(), bmp.width, bmp.height, bmp.rgba));
                }
            }
            let _ = tx.send((items, layout, exe_bmps));
        });
        cx.spawn(async move |this, cx| {
            if let Ok((items, layout, exe_bmps)) = rx.recv_async().await {
                let _ = this.update(cx, |this, cx| {
                    let old_imgs: Vec<Arc<RenderImage>> =
                        this.exe_icons.drain().map(|(_, v)| v).collect();
                    if !old_imgs.is_empty() {
                        cx.defer(move |cx| {
                            for img_arc in old_imgs {
                                cx.drop_image(img_arc, None);
                            }
                        });
                    }
                    for (id, w, h, mut rgba) in exe_bmps {
                        for p in rgba.as_chunks_mut::<4>().0 {
                            p.swap(0, 2);
                        }
                        if let Some(buf) = RgbaImage::from_raw(w, h, rgba) {
                            this.exe_icons.insert(
                                id,
                                Arc::new(RenderImage::new(vec![image::Frame::new(buf)])),
                            );
                        }
                    }
                    this.items = items;
                    this.layout = layout;
                    this.recompute_grid();
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn persist_layout(&self) {
        let layout = self.layout.clone();
        arke_platform::spawn_thread("shell-desktop-layout-save", move || {
            let _ = grid::save(&layout);
        });
    }

    fn start_rename_selected(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selected.iter().next().cloned() else {
            return;
        };
        if let Some(item) = self.items.iter().find(|i| i.id == id && i.path.is_some()) {
            let initial = item
                .path
                .as_ref()
                .and_then(|p| p.file_name())
                .map_or_else(|| item.name.clone(), |n| n.to_string_lossy().into_owned());
            self.renaming = Some((id, initial));
            self.context_menu = None;
            cx.notify();
        }
    }

    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        let Some((id, next_name)) = self.renaming.take() else {
            return;
        };
        let Some(old_path) = self
            .items
            .iter()
            .find(|i| i.id == id)
            .and_then(|i| i.path.clone())
        else {
            cx.notify();
            return;
        };
        let (tx, rx) = flume::bounded(1);
        arke_platform::spawn_thread("shell-desktop-rename", move || {
            let _ = tx.send(rename_desktop_item(&old_path, &next_name));
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.recv_async().await {
                let _ = this.update(cx, |this, cx| {
                    match res {
                        Ok(_) => {
                            this.status_error = None;
                            Self::reload_items(cx);
                        }
                        Err(err) => {
                            this.status_error = Some(format!("Rename failed: {err}"));
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn delete_selected(&mut self, cx: &mut Context<Self>) {
        let paths: Vec<PathBuf> = self
            .items
            .iter()
            .filter(|i| self.selected.contains(&i.id))
            .filter_map(|i| i.path.clone())
            .collect();
        if paths.is_empty() {
            return;
        }
        let (tx, rx) = flume::bounded(1);
        arke_platform::spawn_thread("shell-desktop-recycle", move || {
            let _ = tx.send(recycle_desktop_items(&paths));
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.recv_async().await {
                let _ = this.update(cx, |this, cx| {
                    match res {
                        Ok(()) => {
                            this.selected.clear();
                            this.status_error = None;
                            Self::reload_items(cx);
                        }
                        Err(err) => {
                            this.status_error = Some(format!("Delete failed: {err}"));
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn create_new_folder(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = user_desktop_dir() else {
            return;
        };
        self.context_menu = None;
        let (tx, rx) = flume::bounded(1);
        arke_platform::spawn_thread("shell-desktop-mkdir", move || {
            let _ = tx.send(create_new_desktop_folder(&dir));
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.recv_async().await {
                let _ = this.update(cx, |this, cx| {
                    match res {
                        Ok(_) => {
                            this.status_error = None;
                            Self::reload_items(cx);
                        }
                        Err(err) => {
                            this.status_error = Some(format!("New folder failed: {err}"));
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, ref mut buf)) = self.renaming {
            match event.keystroke.key.as_str() {
                "escape" => {
                    self.renaming = None;
                    cx.notify();
                }
                "enter" => self.commit_rename(cx),
                "backspace" => {
                    buf.pop();
                    cx.notify();
                }
                _ => {
                    if let Some(ch) = &event.keystroke.key_char
                        && !event.keystroke.modifiers.control
                        && !event.keystroke.modifiers.alt
                        && !ch.chars().any(char::is_control)
                    {
                        buf.push_str(ch);
                        cx.notify();
                    }
                }
            }
            return;
        }

        match event.keystroke.key.as_str() {
            "escape" => {
                self.context_menu = None;
                self.selected.clear();
                cx.notify();
            }
            "f2" => self.start_rename_selected(cx),
            "f5" => {
                Self::reload_items(cx);
                self.reload_wallpaper(cx);
            }
            "delete" => self.delete_selected(cx),
            "enter" => {
                for item in self.items.iter().filter(|i| self.selected.contains(&i.id)) {
                    open_desktop_item(item);
                }
            }
            _ => {}
        }
    }

    fn on_surface_mouse_down(&mut self, ev: &MouseDownEvent, cx: &mut Context<Self>) {
        let pos = (f32::from(ev.position.x), f32::from(ev.position.y));
        self.context_menu = None;
        if ev.button == MouseButton::Right {
            self.context_menu = Some((pos.0, pos.1, None));
            cx.notify();
            return;
        }
        if ev.button == MouseButton::Left {
            self.renaming = None;
            if !ev.modifiers.control {
                self.selected.clear();
            }
            self.marquee = Some((pos, pos));
            cx.notify();
        }
    }

    fn on_surface_mouse_move(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        if let Some((start, _)) = self.marquee {
            let end = (f32::from(ev.position.x), f32::from(ev.position.y));
            self.marquee = Some((start, end));
            self.selected = items_in_marquee(&self.placed, start, end);
            cx.notify();
        }
    }

    fn on_surface_mouse_up(&mut self, ev: &MouseUpEvent, cx: &mut Context<Self>) {
        if let Some(drag_id) = self.dragging_item.take() {
            let cell = self
                .metrics()
                .cell_at_point(f32::from(ev.position.x), f32::from(ev.position.y));
            let all_ids: Vec<String> = self.items.iter().map(|i| i.id.clone()).collect();
            self.layout
                .move_item(&drag_id, cell, &all_ids, self.metrics());
            self.recompute_grid();
            self.persist_layout();
            cx.notify();
        }
        if self.marquee.take().is_some() {
            cx.notify();
        }
    }

    fn render_context_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (mx, my, item_id) = self.context_menu.clone()?;
        let left = mx.min((self.surface_w - 220.0).max(0.0));
        let top = my.min((self.surface_h - 210.0).max(0.0));

        let mut rows: Vec<AnyElement> = Vec::new();
        if let Some(id) = item_id {
            let open_item = self.items.iter().find(|i| i.id == id).cloned();
            rows.push(menu_row(
                "ctx-open",
                Icon::Open,
                "Open",
                false,
                cx.listener(move |this, _: &ClickEvent, _, cx| {
                    if let Some(item) = &open_item {
                        open_desktop_item(item);
                    }
                    this.context_menu = None;
                    cx.notify();
                }),
            ));
            rows.push(menu_row(
                "ctx-rename",
                Icon::Rename,
                "Rename (F2)",
                false,
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.start_rename_selected(cx);
                }),
            ));
            rows.push(menu_row(
                "ctx-delete",
                Icon::Trash,
                "Move to Recycle Bin",
                true,
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.context_menu = None;
                    this.delete_selected(cx);
                }),
            ));
        } else {
            rows.push(menu_row(
                "ctx-new-folder",
                Icon::FolderPlus,
                "New folder",
                false,
                cx.listener(|this, _: &ClickEvent, _, cx| this.create_new_folder(cx)),
            ));
            rows.push(menu_row(
                "ctx-open-arke",
                Icon::External,
                "Open Desktop in Arke",
                false,
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    if let (Some(arke), Some(desk)) =
                        (crate::host::find_arke_exe(), user_desktop_dir())
                    {
                        crate::launcher::launch::launch_target_async(
                            arke.to_string_lossy().into_owned(),
                            format!("\"{}\"", desk.display()),
                            false,
                        );
                    }
                    this.context_menu = None;
                    cx.notify();
                }),
            ));
            rows.push(menu_row(
                "ctx-refresh",
                Icon::Refresh,
                "Refresh (F5)",
                false,
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.context_menu = None;
                    Self::reload_items(cx);
                    this.reload_wallpaper(cx);
                }),
            ));
        }

        Some(
            div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(216.0))
                .p(theme::menu_inset())
                .rounded(theme::r_12())
                .bg(theme::overlay())
                .border_1()
                .border_color(theme::line())
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .children(rows)
                .into_any_element(),
        )
    }

    fn item_artwork(&self, item: &DesktopItem) -> AnyElement {
        const ICON_SIDE: f32 = 44.0;
        if let Some(img_arc) = self.exe_icons.get(&item.id) {
            return img(Arc::clone(img_arc))
                .size(px(ICON_SIDE))
                .object_fit(ObjectFit::Contain)
                .into_any_element();
        }
        match item.kind {
            DesktopItemKind::ThisPc => art::place_icon(PlaceArt::ThisPc, px(ICON_SIDE)),
            DesktopItemKind::RecycleBin => art::place_icon(PlaceArt::RecycleBin, px(ICON_SIDE)),
            DesktopItemKind::Folder => art::folder_icon(px(ICON_SIDE)),
            DesktopItemKind::File => {
                let ext = item
                    .path
                    .as_deref()
                    .and_then(std::path::Path::extension)
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let look = arke_core::file_look::Look::of(
                    arke_core::filetype::kind_for_extension(&ext),
                    &ext,
                );
                art::file_look_icon(look, px(ICON_SIDE))
            }
        }
    }

    fn render_desktop_icon(
        &self,
        ix: usize,
        item: &DesktopItem,
        cell: GridCell,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (x, y) = GridMetrics::cell_origin(cell);
        let is_selected = self.selected.contains(&item.id);
        let is_renaming = self
            .renaming
            .as_ref()
            .filter(|(rid, _)| rid == &item.id)
            .map(|(_, text)| text.clone());

        let id_down = item.id.clone();
        let id_rclick = item.id.clone();
        let item_dbl = item.clone();
        let label_text = is_renaming.clone().unwrap_or_else(|| item.name.clone());

        div()
            .id(SharedString::from(format!("desk-item-{ix}")))
            .key_stop()
            .a11y(Role::Button, item.name.clone())
            .cursor_pointer()
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(CELL_W - 2.0))
            .h(px(CELL_H - 2.0))
            .pt(px(5.0))
            .px(px(2.0))
            .pb(px(3.0))
            .rounded(theme::r_8())
            .bg(if is_selected {
                theme::signal_wash()
            } else {
                theme::clear()
            })
            .border_1()
            .border_color(if is_selected {
                theme::signal_line()
            } else {
                theme::clear()
            })
            .hover(|s| s.bg(theme::wash()))
            .flex()
            .flex_col()
            .items_center()
            .justify_start()
            .gap(px(4.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.context_menu = None;
                    if ev.click_count >= 2 {
                        open_desktop_item(&item_dbl);
                        return;
                    }
                    if !ev.modifiers.control {
                        this.selected.clear();
                    }
                    this.selected.insert(id_down.clone());
                    this.dragging_item = Some(id_down.clone());
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.selected.clear();
                    this.selected.insert(id_rclick.clone());
                    this.context_menu = Some((
                        f32::from(ev.position.x),
                        f32::from(ev.position.y),
                        Some(id_rclick.clone()),
                    ));
                    cx.notify();
                }),
            )
            .child(self.item_artwork(item))
            .child(
                div()
                    .w_full()
                    .px(px(4.0))
                    .py(px(1.0))
                    .rounded(theme::r_4())
                    .bg(if is_renaming.is_some() {
                        theme::overlay()
                    } else if self.wallpaper.is_some() && !is_selected {
                        theme::video_tip()
                    } else {
                        theme::clear()
                    })
                    .text_center()
                    .text_size(theme::fs_12())
                    .line_height(px(15.0))
                    .text_color(if is_renaming.is_some() {
                        theme::text()
                    } else {
                        theme::video_ink()
                    })
                    .truncate()
                    .child(label_text),
            )
            .into_any_element()
    }
}

fn menu_row(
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

impl Focusable for DesktopView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for DesktopView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let icons: Vec<AnyElement> = if self.is_primary {
            self.items
                .iter()
                .enumerate()
                .filter_map(|(ix, item)| {
                    let cell = *self.placed.get(&item.id)?;
                    Some(self.render_desktop_icon(ix, item, cell, cx))
                })
                .collect()
        } else {
            Vec::new()
        };

        let marquee_el = self.marquee.map(|(a, b)| {
            let left = a.0.min(b.0);
            let top = a.1.min(b.1);
            let w = (a.0 - b.0).abs().max(1.0);
            let h = (a.1 - b.1).abs().max(1.0);
            div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(w))
                .h(px(h))
                .bg(theme::signal_wash())
                .border_1()
                .border_color(theme::signal_line())
                .rounded(theme::r_4())
        });

        div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| this.on_surface_mouse_down(ev, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| this.on_surface_mouse_down(ev, cx)),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                this.on_surface_mouse_move(ev, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, _, cx| this.on_surface_mouse_up(ev, cx)),
            )
            .ui_font()
            .relative()
            .size_full()
            .bg(theme::stage())
            .overflow_hidden()
            .when_some(
                self.wallpaper.as_ref().map(|w| Arc::clone(&w.image)),
                |el, img_arc| {
                    el.child(
                        img(img_arc)
                            .absolute()
                            .inset_0()
                            .size_full()
                            .object_fit(ObjectFit::Cover),
                    )
                },
            )
            .children(icons)
            .when_some(marquee_el, gpui::ParentElement::child)
            .when_some(self.render_context_menu(cx), gpui::ParentElement::child)
            .when_some(self.status_error.clone(), |el, msg| {
                el.child(
                    div()
                        .absolute()
                        .left(theme::s_16())
                        .bottom(px(self.taskbar_height_px + 16.0))
                        .px(theme::s_12())
                        .py(theme::s_6())
                        .rounded(theme::r_8())
                        .bg(theme::overlay())
                        .border_1()
                        .border_color(theme::danger_line())
                        .text_size(theme::fs_12())
                        .text_color(theme::danger())
                        .child(msg),
                )
            })
    }
}

/// Opens one borderless Desktop Cover window per active display monitor (`height - 1` px each).
pub(crate) fn spawn_desktop_covers(
    taskbar_height_px: i32,
    cx: &mut App,
) -> Vec<WindowHandle<DesktopView>> {
    #[cfg(windows)]
    let monitors = arke_shellguard::win::taskbar::monitor_work_areas();
    #[cfg(not(windows))]
    let monitors: Vec<arke_shellguard::tbwork::MonitorWorkArea> = Vec::new();

    let scale = primary_monitor_scale();
    let mut handles = Vec::new();
    for (idx, mon) in monitors.into_iter().enumerate() {
        let cover_rect = cover_rect_for_monitor(mon.bounds);
        let title = format!("{DESKTOP_WINDOW_PREFIX} {idx}");
        let logical_w = cover_rect.width() as f32 / scale;
        let logical_h = cover_rect.height() as f32 / scale;
        let bounds = Bounds::new(
            point(
                px(cover_rect.left as f32 / scale),
                px(cover_rect.top as f32 / scale),
            ),
            size(px(logical_w), px(logical_h)),
        );
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(gpui::TitlebarOptions {
                title: Some(SharedString::from(title.clone())),
                appears_transparent: true,
                ..Default::default()
            }),
            focus: false,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            ..Default::default()
        };
        let is_primary = mon.primary || idx == 0;
        if let Ok(handle) = cx.open_window(options, move |_window, cx| {
            cx.new(|cx| DesktopView::new(is_primary, logical_w, logical_h, taskbar_height_px, cx))
        }) {
            handles.push(handle);
            let mon_bounds = mon.bounds;
            arke_platform::spawn_thread("shell-cover-pin", move || {
                for _ in 0..40 {
                    if let Some(hwnd) = find_own_window_by_title(&title) {
                        attach_desktop_cover(hwnd, mon_bounds);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            });
        }
    }
    handles
}
