//! Arke SVG icon & pastel artwork renderer for `arke-shell`, reusing `arke_ui::assets::Icon`,
//! `arke_ui::place_art::PlaceArt`, and `arke_ui::file_art` directly so every icon matches Arke's
//! exact visual language.

use std::collections::HashMap;
use std::sync::Arc;

use arke_core::file_look::Look;
use arke_ui::assets::Icon;
use arke_ui::place_art::{PlaceArt, PlaceTone};
use arke_ui::theme;
use gpui::{
    AnyElement, App, Global, Hsla, Pixels, RenderImage, SvgSize, Window, div, img, prelude::*,
    size, svg,
};

const PLACE_SMALL_UP_TO: f32 = 17.0;
const FILE_SMALL_UP_TO: f32 = 24.0;
const MAX_CACHED_ART: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ArtKey {
    Place(PlaceArt, PlaceTone, bool, i32),
    File(Look, bool, i32),
}

#[derive(Default)]
struct ArtCache(HashMap<ArtKey, Arc<RenderImage>>);

impl Global for ArtCache {}

/// Renders one single-color Arke vector SVG [`Icon`] at `side` logical pixels in `color`.
pub(crate) fn ui_icon(icon: Icon, side: Pixels, color: impl Into<Hsla>) -> AnyElement {
    svg()
        .path(icon.path())
        .size(side)
        .flex_none()
        .text_color(color)
        .into_any_element()
}

/// Renders one of Arke's pastel beveled [`PlaceArt`] icons (e.g. `ThisPc`, `RecycleBin`, `Home`)
/// at exact device pixels with GPU VRAM cache bounding.
pub(crate) fn place_icon(art: PlaceArt, side: Pixels) -> AnyElement {
    let small = side <= theme::scaled_px(PLACE_SMALL_UP_TO);
    img(move |window: &mut Window, cx: &mut App| {
        let px = (f32::from(side) * window.scale_factor()).round().max(1.0) as i32;
        render_cached(
            ArtKey::Place(art, PlaceTone::Default, small, px),
            window,
            cx,
        )
        .map(Ok)
    })
    .size(side)
    .flex_none()
    .into_any_element()
}

/// Renders one of Arke's pastel [`arke_ui::file_art`] file-type icons at exact device pixels.
pub(crate) fn file_look_icon(look: Look, side: Pixels) -> AnyElement {
    let small = side <= theme::scaled_px(FILE_SMALL_UP_TO);
    img(move |window: &mut Window, cx: &mut App| {
        let px = (f32::from(side) * window.scale_factor()).round().max(1.0) as i32;
        render_cached(ArtKey::File(look, small, px), window, cx).map(Ok)
    })
    .size(side)
    .flex_none()
    .into_any_element()
}

/// Renders Arke's signature layered pastel folder icon at `side` logical pixels.
pub(crate) fn folder_icon(side: Pixels) -> AnyElement {
    let layer = |icon: Icon, color: gpui::Rgba| {
        svg()
            .absolute()
            .inset_0()
            .size(side)
            .path(icon.path())
            .text_color(color)
    };
    if side <= theme::scaled_px(24.0) {
        let (back, front) = theme::folder_colors();
        div()
            .relative()
            .size(side)
            .flex_none()
            .child(layer(Icon::FolderBack, back))
            .child(layer(Icon::FolderFront, front))
            .into_any_element()
    } else {
        let (_, front) = theme::folder_colors();
        let (back, paper, lip) = theme::folder_depth_colors();
        div()
            .relative()
            .size(side)
            .flex_none()
            .child(layer(Icon::FolderLgBack, back))
            .child(layer(Icon::FolderLgPaper, paper))
            .child(layer(Icon::FolderLgFront, front))
            .child(layer(Icon::FolderLgLip, lip))
            .into_any_element()
    }
}

/// Renders a crisp 2×2 four-tile Start emblem inspired by RustyFiles' `start_button.rs` and
/// Windows 11, using Arke's neutral ink tokens so it harmonizes cleanly with any Windows accent
/// color (never turning loud alarm-red when the user chooses a warm accent).
pub(crate) fn start_emblem(active: bool) -> AnyElement {
    let primary = theme::text();
    let secondary = if active {
        theme::text()
    } else {
        theme::text_muted()
    };
    let cell = |color: gpui::Rgba| {
        div()
            .w(gpui::px(7.0))
            .h(gpui::px(7.0))
            .rounded(gpui::px(1.5))
            .bg(color)
    };
    div()
        .w(gpui::px(16.0))
        .h(gpui::px(16.0))
        .flex()
        .flex_col()
        .justify_between()
        .child(
            div()
                .flex()
                .justify_between()
                .child(cell(primary))
                .child(cell(secondary)),
        )
        .child(
            div()
                .flex()
                .justify_between()
                .child(cell(secondary))
                .child(cell(primary)),
        )
        .into_any_element()
}

fn render_cached(key: ArtKey, window: &mut Window, cx: &mut App) -> Option<Arc<RenderImage>> {
    if let Some(existing) = cx.default_global::<ArtCache>().0.get(&key) {
        return Some(Arc::clone(existing));
    }
    let (svg_str, side_px) = match key {
        ArtKey::Place(art, tone, small, px) => (arke_ui::place_art::svg(art, tone, small), px),
        ArtKey::File(look, small, px) => (arke_ui::file_art::svg(&look, small), px),
    };
    let renderer = cx.svg_renderer();
    let dp = gpui::DevicePixels(side_px);
    let image = renderer
        .parse_svg(svg_str.as_bytes())
        .and_then(|parsed| renderer.render_parsed(&parsed, SvgSize::ExactSize(size(dp, dp))))
        .ok()?;

    let cache = &mut cx.default_global::<ArtCache>().0;
    let evicted = if cache.len() >= MAX_CACHED_ART {
        std::mem::take(cache)
    } else {
        HashMap::new()
    };
    cache.insert(key, Arc::clone(&image));
    for (_, old_img) in evicted {
        cx.drop_image(old_img, Some(window));
    }
    Some(image)
}

/// Synchronizes `arke_ui::theme` with Windows' live dark/light mode and user accent color so
/// `arke-shell` looks natively at home alongside both Arke and Windows 11.
pub(crate) fn sync_system_theme() -> bool {
    #[cfg(windows)]
    {
        let dark = read_windows_system_dark();
        theme::set_dark(dark);
        if let Some(accent) = arke_platform::windows::system_accent() {
            theme::set_accent(Some(accent));
        }
        dark
    }
    #[cfg(not(windows))]
    {
        theme::set_dark(true);
        true
    }
}

#[cfg(windows)]
fn read_windows_system_dark() -> bool {
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;
    const PERSONALIZE: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
    // `SystemUsesLightTheme` controls the Windows taskbar (0 = Dark, 1 = Light).
    let light = arke_platform::windows::read_reg_dword(
        HKEY_CURRENT_USER,
        PERSONALIZE,
        "SystemUsesLightTheme",
    )
    .or_else(|| {
        arke_platform::windows::read_reg_dword(HKEY_CURRENT_USER, PERSONALIZE, "AppsUseLightTheme")
    })
    .unwrap_or(0);
    light == 0
}
