//! Lightweight `Win+Shift+S` screen snip capture (GDI `BitBlt` off UI thread + interactive crop
//! overlay copying PNG to the Windows clipboard via `arke-platform`).

use std::io::Cursor;
use std::sync::Arc;

use arke_shellguard::tbwork::Rect;
use arke_ui::components::{Button, ButtonSize, ButtonVariant};
use arke_ui::theme::{self, UiFont as _};
use gpui::{
    ClickEvent, Context, FocusHandle, Focusable, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ObjectFit, RenderImage, Window, div, img, prelude::*, px,
};
use image::{ImageFormat, RgbaImage};

use crate::launcher::view::CloseCallback;

/// Captured screen bitmap ready for cropping and clipboard export.
pub(crate) struct CapturedScreen {
    /// Width in pixels.
    pub(crate) width: u32,
    /// Height in pixels.
    pub(crate) height: u32,
    /// Straight RGBA pixel data (`width * height * 4`).
    pub(crate) rgba: Vec<u8>,
    /// Pre-converted BGRA `RenderImage` for GPUI overlay display.
    pub(crate) preview: Arc<RenderImage>,
}

/// Clamps and normalizes a user drag selection into `(x, y, w, h)` inside `(img_w, img_h)`.
#[must_use]
pub(crate) fn clamp_crop_rect(
    start: (f32, f32),
    end: (f32, f32),
    img_w: u32,
    img_h: u32,
) -> Option<(u32, u32, u32, u32)> {
    if img_w == 0 || img_h == 0 {
        return None;
    }
    let max_x = img_w as f32;
    let max_y = img_h as f32;
    let x0 = start.0.min(end.0).clamp(0.0, max_x);
    let y0 = start.1.min(end.1).clamp(0.0, max_y);
    let x1 = start.0.max(end.0).clamp(0.0, max_x);
    let y1 = start.1.max(end.1).clamp(0.0, max_y);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "coordinates are clamped into 0..=img_w/img_h"
    )]
    let (rx, ry, rw, rh) = (
        x0.floor() as u32,
        y0.floor() as u32,
        (x1 - x0).round() as u32,
        (y1 - y0).round() as u32,
    );
    if rw < 2 || rh < 2 {
        return None;
    }
    let rw = rw.min(img_w.saturating_sub(rx));
    let rh = rh.min(img_h.saturating_sub(ry));
    (rw >= 2 && rh >= 2).then_some((rx, ry, rw, rh))
}

/// Captures `rect` of the live desktop screen via Win32 GDI `BitBlt` off the UI thread.
#[must_use]
pub(crate) fn capture_screen_rect(rect: Rect) -> Option<CapturedScreen> {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap,
            CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HGDIOBJ,
            ReleaseDC, SRCCOPY, SelectObject,
        };

        if !rect.is_valid() {
            return None;
        }
        let w = rect.width();
        let h = rect.height();
        let wu = w.cast_unsigned();
        let hu = h.cast_unsigned();

        // SAFETY: querying screen device context; released before returning.
        let screen_dc = unsafe { GetDC(None) };
        if screen_dc.is_invalid() {
            return None;
        }
        // SAFETY: creating compatible memory DC.
        let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
        if mem_dc.is_invalid() {
            // SAFETY: releasing screen DC acquired above.
            let _ = unsafe { ReleaseDC(None, screen_dc) };
            return None;
        }
        // SAFETY: creating bitmap sized to `rect`.
        let hbmp = unsafe { CreateCompatibleBitmap(screen_dc, w, h) };
        if hbmp.is_invalid() {
            // SAFETY: releasing memory DC created above.
            let _ = unsafe { DeleteDC(mem_dc) };
            // SAFETY: releasing screen DC acquired above.
            let _ = unsafe { ReleaseDC(None, screen_dc) };
            return None;
        }

        // SAFETY: selecting `hbmp` into our memory DC.
        let old = unsafe { SelectObject(mem_dc, HGDIOBJ(hbmp.0)) };
        // SAFETY: copying pixels from `screen_dc` into `mem_dc`.
        let blitted = unsafe {
            BitBlt(
                mem_dc,
                0,
                0,
                w,
                h,
                Some(screen_dc),
                rect.left,
                rect.top,
                SRCCOPY,
            )
        }
        .is_ok();

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(0),
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let byte_len = (wu as usize).saturating_mul(hu as usize).saturating_mul(4);
        let mut bgra = vec![0u8; byte_len];
        let got_bits = blitted && {
            // SAFETY: `bgra` has exact byte capacity for `w * h * 4` 32-bpp pixels.
            let lines = unsafe {
                GetDIBits(
                    mem_dc,
                    hbmp,
                    0,
                    hu,
                    Some(bgra.as_mut_ptr().cast()),
                    &raw mut bmi,
                    DIB_RGB_COLORS,
                )
            };
            lines > 0
        };

        // SAFETY: restoring previous GDI object.
        let _ = unsafe { SelectObject(mem_dc, old) };
        // SAFETY: freeing GDI bitmap.
        let _ = unsafe { DeleteObject(HGDIOBJ(hbmp.0)) };
        // SAFETY: freeing memory DC.
        let _ = unsafe { DeleteDC(mem_dc) };
        // SAFETY: releasing screen DC.
        let _ = unsafe { ReleaseDC(None, screen_dc) };

        if !got_bits {
            return None;
        }
        // Fix opaque alpha on captured screen pixels.
        for px in bgra.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        let mut rgba = bgra.clone();
        for px in rgba.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        let preview_buf = RgbaImage::from_raw(wu, hu, bgra)?;
        let preview = Arc::new(RenderImage::new(vec![image::Frame::new(preview_buf)]));
        Some(CapturedScreen {
            width: wu,
            height: hu,
            rgba,
            preview,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = rect;
        None
    }
}

/// Crops `capture` to `(x, y, w, h)`, encodes PNG bytes, and writes them to the clipboard (or
/// saves a PNG under `%USERPROFILE%\Pictures\Screenshots` as fallback).
pub(crate) fn copy_crop_to_clipboard(capture: &CapturedScreen, crop: (u32, u32, u32, u32)) {
    let Some(full) = RgbaImage::from_raw(capture.width, capture.height, capture.rgba.clone())
    else {
        return;
    };
    let sub = image::imageops::crop_imm(&full, crop.0, crop.1, crop.2, crop.3).to_image();
    let mut png_bytes = Vec::new();
    if sub
        .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
        .is_err()
    {
        return;
    }
    #[cfg(windows)]
    {
        // Write standard PNG clipboard format if available, and also save a timestamped PNG copy
        // in `%USERPROFILE%\Pictures\Screenshots` when the clipboard is busy.
        let saved_clip = copy_png_to_win32_clipboard(&png_bytes);
        if !saved_clip && let Some(profile) = std::env::var_os("USERPROFILE") {
            let dir = std::path::PathBuf::from(profile)
                .join("Pictures")
                .join("Screenshots");
            if std::fs::create_dir_all(&dir).is_ok() {
                let ts = jiff::Zoned::now().strftime("%Y%m%d-%H%M%S");
                let _ = std::fs::write(dir.join(format!("Arke-Snip-{ts}.png")), &png_bytes);
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = png_bytes;
    }
}

#[cfg(windows)]
fn copy_png_to_win32_clipboard(png: &[u8]) -> bool {
    use windows::Win32::Foundation::{HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::core::w;

    // SAFETY: static NUL-terminated clipboard format name.
    let fmt = unsafe { RegisterClipboardFormatW(w!("PNG")) };
    if fmt == 0 {
        return false;
    }
    // SAFETY: opening clipboard without owner window; closed unconditionally below.
    if unsafe { OpenClipboard(None) }.is_err() {
        return false;
    }
    // SAFETY: clipboard is currently open.
    let _ = unsafe { EmptyClipboard() };

    let ok = (|| {
        // SAFETY: allocating `GMEM_MOVEABLE` global memory block for clipboard ownership.
        let hmem: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE, png.len()) }.ok()?;
        // SAFETY: locking freshly allocated `hmem`.
        let ptr = unsafe { GlobalLock(hmem) };
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is writable for `png.len()` bytes.
        unsafe { core::ptr::copy_nonoverlapping(png.as_ptr(), ptr.cast::<u8>(), png.len()) };
        // SAFETY: unlocking `hmem` before transferring ownership to clipboard.
        let _ = unsafe { GlobalUnlock(hmem) };
        // SAFETY: transferring `hmem` ownership to Windows clipboard while open.
        unsafe { SetClipboardData(fmt, Some(HANDLE(hmem.0))) }.ok()?;
        Some(())
    })()
    .is_some();

    // SAFETY: balances successful `OpenClipboard` above.
    let _ = unsafe { CloseClipboard() };
    ok
}

/// Interactive drag-to-crop snip overlay GPUI view.
pub(crate) struct SnipOverlayView {
    focus: FocusHandle,
    capture: Arc<CapturedScreen>,
    drag: Option<((f32, f32), (f32, f32))>,
    on_close: CloseCallback,
}

impl SnipOverlayView {
    /// Creates a new [`SnipOverlayView`] displaying `capture`.
    pub(crate) fn new(
        capture: Arc<CapturedScreen>,
        on_close: CloseCallback,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            focus: cx.focus_handle(),
            capture,
            drag: None,
            on_close,
        }
    }

    fn finish_and_drop(
        &mut self,
        crop: Option<(u32, u32, u32, u32)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(c) = crop {
            let cap = Arc::clone(&self.capture);
            arke_platform::spawn_thread("shell-snip-copy", move || {
                copy_crop_to_clipboard(&cap, c);
            });
        }
        let preview = Arc::clone(&self.capture.preview);
        cx.defer(move |cx| cx.drop_image(preview, None));
        (self.on_close)(window, cx);
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" {
            self.finish_and_drop(None, window, cx);
        }
    }
}

impl Focusable for SnipOverlayView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for SnipOverlayView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sel_el = self.drag.map(|(a, b)| {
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
                .border_2()
                .border_color(theme::signal())
        });

        div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    let pt = (f32::from(ev.position.x), f32::from(ev.position.y));
                    this.drag = Some((pt, pt));
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if let Some((start, _)) = this.drag {
                    this.drag = Some((start, (f32::from(ev.position.x), f32::from(ev.position.y))));
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    if let Some((start, _)) = this.drag.take() {
                        let end = (f32::from(ev.position.x), f32::from(ev.position.y));
                        let crop =
                            clamp_crop_rect(start, end, this.capture.width, this.capture.height);
                        this.finish_and_drop(crop, window, cx);
                    }
                }),
            )
            .ui_font()
            .relative()
            .size_full()
            .cursor_crosshair()
            .child(
                img(Arc::clone(&self.capture.preview))
                    .absolute()
                    .inset_0()
                    .size_full()
                    .object_fit(ObjectFit::Fill),
            )
            .child(div().absolute().inset_0().bg(theme::scrim()))
            .when_some(sel_el, gpui::ParentElement::child)
            .child(
                div()
                    .absolute()
                    .top(theme::s_16())
                    .left(theme::s_16())
                    .px(theme::s_12())
                    .py(theme::s_8())
                    .rounded(theme::r_8())
                    .bg(theme::overlay())
                    .border_1()
                    .border_color(theme::line())
                    .flex()
                    .items_center()
                    .gap(theme::s_8())
                    .child(
                        div()
                            .text_size(theme::fs_12())
                            .text_color(theme::text())
                            .child("Drag to copy region to clipboard (Esc to cancel)"),
                    )
                    .child(
                        Button::new("snip-full", "Full Screen")
                            .variant(ButtonVariant::Primary)
                            .size(ButtonSize::Small)
                            .key_stop()
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                let w = this.capture.width;
                                let h = this.capture.height;
                                this.finish_and_drop(Some((0, 0, w, h)), window, cx);
                            })),
                    )
                    .child(
                        Button::new("snip-cancel", "Cancel")
                            .variant(ButtonVariant::Subtle)
                            .size(ButtonSize::Small)
                            .key_stop()
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.finish_and_drop(None, window, cx);
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_reverse_and_out_of_bounds_snip_rects() {
        assert_eq!(
            clamp_crop_rect((500.0, 400.0), (100.0, 200.0), 1920, 1080),
            Some((100, 200, 400, 200))
        );
        assert_eq!(
            clamp_crop_rect((10.0, 10.0), (10.5, 10.5), 1920, 1080),
            None
        );
        assert_eq!(
            clamp_crop_rect((-50.0, -20.0), (2500.0, 1200.0), 1920, 1080),
            Some((0, 0, 1920, 1080))
        );
    }
}
