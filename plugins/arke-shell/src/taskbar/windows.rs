//! Off-UI-thread Win32 window enumeration, high-DPI 64×64 icon extraction (using Arke's
//! `IShellItemImageFactory` first, falling back to `WM_GETICON(ICON_BIG)`), window
//! activation/minimization/Show Desktop, and Windows 11 DWM Acrylic/borderless taskbar styling.

#[cfg(windows)]
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::time::Duration;

use arke_shellguard::tbwork::Rect;

use crate::taskbar::model::{AppIconBitmap, RunningWindow};

/// Logical display size of taskbar app icons (`28×28` logical px inside `42×40` buttons).
pub(crate) const TASKBAR_ICON_LOGICAL_PX: f32 = 28.0;

/// Live background tracker streaming top-level taskbar windows over `flume`.
pub(crate) struct WindowTracker {
    stop: Arc<AtomicBool>,
    rx: flume::Receiver<Vec<RunningWindow>>,
}

impl WindowTracker {
    /// Spawns a background thread enumerating visible top-level windows and watching changes.
    #[must_use]
    pub(crate) fn start(dpi_scale: f32) -> Self {
        let (tx, rx) = flume::bounded(8);
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(windows)]
        {
            let stop_bg = Arc::clone(&stop);
            arke_platform::spawn_thread("shell-win-tracker", move || {
                run_tracker_loop(&tx, &stop_bg, dpi_scale);
            });
        }
        #[cfg(not(windows))]
        {
            let _ = (tx, dpi_scale);
        }
        Self { stop, rx }
    }

    /// Channel delivering fresh snapshots of running top-level windows.
    #[must_use]
    pub(crate) const fn receiver(&self) -> &flume::Receiver<Vec<RunningWindow>> {
        &self.rx
    }
}

impl Drop for WindowTracker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Resamples an RGBA icon bitmap using Lanczos3 to exact 1:1 physical pixels (`target_px`),
/// eliminating GPUI's un-mipped bilinear aliasing ("jaggies") when icons are shrunk on screen.
#[must_use]
pub(crate) fn resample_icon_lanczos(bmp: AppIconBitmap, target_px: u32) -> AppIconBitmap {
    let side = target_px.clamp(16, 256);
    if bmp.width == side && bmp.height == side {
        return bmp;
    }
    let Some(img) = image::RgbaImage::from_raw(bmp.width, bmp.height, bmp.rgba) else {
        return AppIconBitmap {
            width: 0,
            height: 0,
            rgba: Vec::new(),
        };
    };
    let resized = image::imageops::resize(&img, side, side, image::imageops::FilterType::Lanczos3);
    AppIconBitmap {
        width: side,
        height: side,
        rgba: resized.into_raw(),
    }
}

/// Loads a crisp, anti-aliased icon for `path` at exact 1:1 physical device pixels
/// (`(display_logical_px * dpi_scale).round()`), supersampled 2× from Windows' shell icon factory
/// and downscaled with Lanczos3 off the UI thread.
#[must_use]
pub(crate) fn load_crisp_icon_bitmap(
    path: &Path,
    display_logical_px: f32,
    dpi_scale: f32,
) -> Option<AppIconBitmap> {
    let target_px = (display_logical_px * dpi_scale.max(1.0))
        .round()
        .clamp(16.0, 128.0) as u32;
    let fetch_px = target_px.saturating_mul(2).clamp(64, 128);
    let raw = load_file_icon_bitmap(path, fetch_px)?;
    let out = resample_icon_lanczos(raw, target_px);
    (!out.rgba.is_empty()).then_some(out)
}

/// Loads a crisp high-DPI (`size_px × size_px`) icon for a file/executable/shortcut off the UI
/// thread using Arke's `IShellItemImageFactory` (`SIIGBF_ICONONLY`).
#[must_use]
pub(crate) fn load_file_icon_bitmap(path: &Path, size_px: u32) -> Option<AppIconBitmap> {
    #[cfg(windows)]
    {
        let thumb = arke_platform::windows::icons::file_icon(path, size_px)?;
        Some(AppIconBitmap {
            width: thumb.width,
            height: thumb.height,
            rgba: thumb.rgba,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (path, size_px);
        None
    }
}

/// Captures a smooth, aspect-preserving live preview thumbnail of top-level window `hwnd_raw` off
/// the UI thread using `PrintWindow(..., PW_RENDERFULLCONTENT)` (supports D3D/GPUI/Chrome/Electron
/// windows even when occluded). Returns `None` for minimized or blank/protected windows.
#[must_use]
#[cfg_attr(
    windows,
    expect(
        clippy::too_many_lines,
        reason = "single self-contained Win32 GDI PrintWindow capture with deterministic handle cleanup"
    )
)]
pub(crate) fn capture_window_thumbnail(
    hwnd_raw: isize,
    max_width_px: u32,
    max_height_px: u32,
) -> Option<AppIconBitmap> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{HWND, RECT};
        use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
        use windows::Win32::Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
            DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HGDIOBJ, ReleaseDC, SelectObject,
        };
        use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindow};

        // `PW_RENDERFULLCONTENT` (2) captures DirectComposition / D3D / Chrome / GPUI windows.
        const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);

        if hwnd_raw == 0 || max_width_px < 16 || max_height_px < 16 {
            return None;
        }
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        // SAFETY: read-only window validity check.
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return None;
        }
        // SAFETY: minimized windows have no live surface; let caller render a clean minimized card.
        if unsafe { IsIconic(hwnd) }.as_bool() {
            return None;
        }

        let mut rect = RECT::default();
        // SAFETY: querying visible DWM frame bounds into stack `RECT`.
        let dwm_ok = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut rect).cast(),
                u32::try_from(size_of::<RECT>()).unwrap_or(16),
            )
        }
        .is_ok();
        if !dwm_ok || rect.right <= rect.left || rect.bottom <= rect.top {
            // SAFETY: fallback window bounds query.
            if unsafe { GetWindowRect(hwnd, &raw mut rect) }.is_err() {
                return None;
            }
        }
        let src_w = rect.right.saturating_sub(rect.left);
        let src_h = rect.bottom.saturating_sub(rect.top);
        if src_w < 32 || src_h < 32 || src_w > 4096 || src_h > 2560 {
            return None;
        }

        // SAFETY: acquiring screen DC; released below.
        let screen_dc = unsafe { GetDC(None) };
        if screen_dc.is_invalid() {
            return None;
        }
        // SAFETY: creating compatible memory DC; deleted below.
        let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
        // SAFETY: releasing screen DC.
        let _ = unsafe { ReleaseDC(None, screen_dc) };
        if mem_dc.is_invalid() {
            return None;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(40),
                biWidth: src_w,
                biHeight: -src_h, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: allocating top-down 32-bit DIB section owned until `DeleteObject`.
        let hbm = unsafe {
            CreateDIBSection(
                Some(mem_dc),
                &raw const bmi,
                DIB_RGB_COLORS,
                &raw mut bits,
                None,
                0,
            )
        }
        .ok();
        let Some(hbm) = hbm else {
            // SAFETY: freeing memory DC.
            let _ = unsafe { DeleteDC(mem_dc) };
            return None;
        };
        if bits.is_null() {
            // SAFETY: freeing DIB bitmap.
            let _ = unsafe { DeleteObject(HGDIOBJ(hbm.0)) };
            // SAFETY: freeing memory DC.
            let _ = unsafe { DeleteDC(mem_dc) };
            return None;
        }

        // SAFETY: selecting DIB into `mem_dc`; restored before deletion.
        let old = unsafe { SelectObject(mem_dc, HGDIOBJ(hbm.0)) };
        // SAFETY: rendering window contents into our memory DC.
        let printed = unsafe { PrintWindow(hwnd, mem_dc, PW_RENDERFULLCONTENT) }.as_bool();

        let pixel_count = (src_w as usize).saturating_mul(src_h as usize);
        let byte_len = pixel_count.saturating_mul(4);
        let rgba_full: Option<Vec<u8>> = if printed && byte_len > 0 {
            // SAFETY: `bits` points to `byte_len` valid BGRA bytes for the lifetime of `hbm`.
            let raw = unsafe { std::slice::from_raw_parts(bits.cast::<u8>(), byte_len) };
            let mut non_zero = false;
            let mut rgba = vec![0u8; byte_len];
            for (dst, src) in rgba
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(raw.as_chunks::<4>().0.iter())
            {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = 255;
                if src[0] != 0 || src[1] != 0 || src[2] != 0 {
                    non_zero = true;
                }
            }
            non_zero.then_some(rgba)
        } else {
            None
        };

        // SAFETY: restoring previous GDI object.
        let _ = unsafe { SelectObject(mem_dc, old) };
        // SAFETY: deleting DIB bitmap.
        let _ = unsafe { DeleteObject(HGDIOBJ(hbm.0)) };
        // SAFETY: deleting memory DC.
        let _ = unsafe { DeleteDC(mem_dc) };

        let rgba = rgba_full?;
        let full_img = image::RgbaImage::from_raw(src_w as u32, src_h as u32, rgba)?;
        let scale = (max_width_px as f32 / src_w as f32)
            .min(max_height_px as f32 / src_h as f32)
            .min(1.0);
        let dst_w = ((src_w as f32 * scale).round() as u32).clamp(16, max_width_px);
        let dst_h = ((src_h as f32 * scale).round() as u32).clamp(16, max_height_px);
        let thumb = image::imageops::resize(
            &full_img,
            dst_w,
            dst_h,
            image::imageops::FilterType::Triangle,
        );
        Some(AppIconBitmap {
            width: dst_w,
            height: dst_h,
            rgba: thumb.into_raw(),
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd_raw, max_width_px, max_height_px);
        None
    }
}

/// Always restores (if minimized) and brings `hwnd_raw` to foreground (used by Window Preview cards).
pub(crate) fn activate_window(hwnd_raw: isize) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow,
        };

        if hwnd_raw == 0 {
            return;
        }
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        // SAFETY: read-only iconic check.
        if unsafe { IsIconic(hwnd) }.as_bool() {
            // SAFETY: restoring minimized window.
            let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
        }
        // SAFETY: bringing target window to foreground.
        let _ = unsafe { SetForegroundWindow(hwnd) };
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd_raw;
    }
}

/// Queries the primary monitor's DPI scale factor (e.g. `1.0`, `1.25`, `1.5`, `2.0`).
#[must_use]
pub(crate) fn primary_monitor_scale() -> f32 {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Gdi::{GetDC, GetDeviceCaps, LOGPIXELSX, ReleaseDC};
        // SAFETY: querying screen DC for horizontal logical DPI; released immediately below.
        let hdc = unsafe { GetDC(None) };
        if hdc.is_invalid() {
            return 1.0;
        }
        // SAFETY: read-only device capability query.
        let dpi = unsafe { GetDeviceCaps(Some(hdc), LOGPIXELSX) };
        // SAFETY: releasing screen DC acquired above.
        let _ = unsafe { ReleaseDC(None, hdc) };
        if dpi >= 96 {
            (dpi as f32 / 96.0).clamp(1.0, 3.0)
        } else {
            1.0
        }
    }
    #[cfg(not(windows))]
    {
        1.0
    }
}

/// Activates `hwnd` (restoring if minimized), or minimizes it if it is already foreground.
pub(crate) fn toggle_or_activate_window(hwnd_raw: isize) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, IsIconic, SW_MINIMIZE, SW_RESTORE, SetForegroundWindow, ShowWindow,
        };

        if hwnd_raw == 0 {
            return;
        }
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        // SAFETY: read-only Win32 query.
        let fg = unsafe { GetForegroundWindow() };
        // SAFETY: `IsIconic` safely validates `hwnd`.
        let iconic = unsafe { IsIconic(hwnd) }.as_bool();
        if iconic {
            // SAFETY: restoring minimized window.
            let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
            // SAFETY: bringing restored window to foreground.
            let _ = unsafe { SetForegroundWindow(hwnd) };
        } else if fg == hwnd {
            // SAFETY: minimizing already-active window (standard Windows taskbar click toggle).
            let _ = unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
        } else {
            // SAFETY: bringing target window to foreground.
            let _ = unsafe { SetForegroundWindow(hwnd) };
        }
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd_raw;
    }
}

/// Posts `WM_CLOSE` asynchronously to `hwnd_raw`.
pub(crate) fn close_window(hwnd_raw: isize) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};

        if hwnd_raw == 0 {
            return;
        }
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        // SAFETY: asynchronous `WM_CLOSE` post to top-level window.
        let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd_raw;
    }
}

/// Minimizes all visible normal top-level windows (Show Desktop), returning the HWNDs minimized so
/// a second Show Desktop press can restore them cleanly.
pub(crate) fn toggle_show_desktop(previously_minimized: &mut Vec<isize>) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            IsIconic, IsWindow, SW_MINIMIZE, SW_RESTORE, ShowWindow,
        };

        if !previously_minimized.is_empty() {
            for raw in previously_minimized.drain(..).rev() {
                let hwnd = HWND(raw as *mut core::ffi::c_void);
                // SAFETY: validating handle before restoring.
                if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                    // SAFETY: restoring previously minimized window.
                    let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
                }
            }
            return;
        }

        let mut cache = HashMap::new();
        let live = enumerate_taskbar_windows(&mut cache, 1.0);
        for w in live {
            if !w.minimized && w.hwnd != 0 {
                let hwnd = HWND(w.hwnd as *mut core::ffi::c_void);
                // SAFETY: checking current iconic state.
                if !unsafe { IsIconic(hwnd) }.as_bool() {
                    // SAFETY: minimizing normal app window for Show Desktop.
                    let _ = unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
                    previously_minimized.push(w.hwnd);
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        previously_minimized.clear();
    }
}

/// Applies borderless topmost non-activating taskbar styles, Windows 11 dark/light DWM frame,
/// flat square corners (so the full-width bottom bar sits flush against screen edges), and
/// pins the window to exact device pixels `rect`.
pub(crate) fn style_and_position_taskbar_window(hwnd_raw: isize, rect: Rect, dark: bool) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Dwm::{
            DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
            DwmSetWindowAttribute,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            GWL_EXSTYLE, GWL_STYLE, GetWindowLongPtrW, HWND_TOPMOST, SWP_FRAMECHANGED,
            SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowLongPtrW, SetWindowPos, WS_BORDER, WS_CAPTION,
            WS_DLGFRAME, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
            WS_POPUP, WS_THICKFRAME,
        };
        use windows::core::BOOL;

        if hwnd_raw == 0 || !rect.is_valid() {
            return;
        }
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);

        let dark_val = BOOL::from(dark);
        // SAFETY: setting DWM dark-mode attribute on our own taskbar window.
        let _ = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&raw const dark_val).cast(),
                u32::try_from(size_of::<BOOL>()).unwrap_or(4),
            )
        };
        let corner = DWMWCP_DONOTROUND;
        // SAFETY: disabling rounded window corners on our full-width edge-to-edge taskbar.
        let _ = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&raw const corner).cast(),
                u32::try_from(size_of_val(&corner)).unwrap_or(4),
            )
        };

        // SAFETY: reading current window style of our own taskbar window.
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) }.cast_unsigned();
        let strip = (WS_CAPTION.0 | WS_THICKFRAME.0 | WS_BORDER.0 | WS_DLGFRAME.0) as usize;
        let new_style = (style & !strip) | (WS_POPUP.0 as usize);
        // SAFETY: applying borderless popup style to our own taskbar window.
        let _ = unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, new_style.cast_signed()) };

        // SAFETY: reading current extended style of our own taskbar window.
        let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) }.cast_unsigned();
        let new_ex = (ex & !(WS_EX_APPWINDOW.0 as usize))
            | (WS_EX_TOOLWINDOW.0 as usize)
            | (WS_EX_TOPMOST.0 as usize)
            | (WS_EX_NOACTIVATE.0 as usize);
        // SAFETY: applying topmost non-activating toolwindow style so our taskbar never appears in
        // Alt+Tab or steals focus when clicked.
        let _ = unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex.cast_signed()) };

        // SAFETY: positioning our taskbar window to exact monitor bottom strip pixels.
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                rect.left,
                rect.top,
                rect.width(),
                rect.height(),
                SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
        };
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd_raw, rect, dark);
    }
}

/// Finds the first visible top-level window belonging to this process whose title matches `title`.
#[must_use]
pub(crate) fn find_own_window_by_title(title: &str) -> Option<isize> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{HWND, LPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            EnumWindows, GetWindowTextW, GetWindowThreadProcessId,
        };
        use windows::core::BOOL;

        struct Search<'a> {
            my_pid: u32,
            target: &'a str,
            found: Option<isize>,
        }

        unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            if lparam.0 == 0 {
                return BOOL(0);
            }
            // SAFETY: `lparam` points to `Search` on `find_own_window_by_title`'s stack.
            let state = unsafe { &mut *(lparam.0 as *mut Search<'_>) };
            let mut pid = 0u32;
            // SAFETY: `hwnd` was supplied by `EnumWindows`.
            let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
            if pid != state.my_pid {
                return BOOL(1);
            }
            let mut buf = [0u16; 256];
            // SAFETY: `buf` is writable for 256 UTF-16 code units.
            let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
            if len > 0 {
                let text = String::from_utf16_lossy(&buf[..len as usize]);
                if text == state.target {
                    state.found = Some(hwnd.0 as isize);
                    return BOOL(0);
                }
            }
            BOOL(1)
        }

        let mut search = Search {
            my_pid: std::process::id(),
            target: title,
            found: None,
        };
        let ptr = (&raw mut search) as isize;
        // SAFETY: `search` outlives `EnumWindows` and `cb` never panics.
        let _ = unsafe { EnumWindows(Some(cb), LPARAM(ptr)) };
        search.found
    }
    #[cfg(not(windows))]
    {
        let _ = title;
        None
    }
}

#[cfg(windows)]
fn run_tracker_loop(tx: &flume::Sender<Vec<RunningWindow>>, stop: &AtomicBool, dpi_scale: f32) {
    let mut last_sig: Vec<(isize, String, bool, bool)> = Vec::new();
    let mut icon_cache: HashMap<String, Option<AppIconBitmap>> = HashMap::new();
    while !stop.load(Ordering::Acquire) {
        let windows = enumerate_taskbar_windows(&mut icon_cache, dpi_scale);
        if icon_cache.len() > 256 {
            icon_cache.clear();
        }
        let mut sig: Vec<(isize, String, bool, bool)> = windows
            .iter()
            .map(|w| (w.hwnd, w.title.clone(), w.active, w.minimized))
            .collect();
        sig.sort_by_key(|(hwnd, _, _, _)| *hwnd);
        if sig != last_sig {
            last_sig = sig;
            let _ = tx.try_send(windows);
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[cfg(windows)]
#[expect(
    clippy::too_many_lines,
    reason = "single Win32 EnumWindows callback inspecting visibility, cloak, owner, and high-DPI shell icons"
)]
pub(crate) fn enumerate_taskbar_windows(
    icon_cache: &mut HashMap<String, Option<AppIconBitmap>>,
    dpi_scale: f32,
) -> Vec<RunningWindow> {
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetWindow,
        GetWindowLongPtrW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
        WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    };
    use windows::core::BOOL;

    struct Collect<'a> {
        my_pid: u32,
        fg: HWND,
        dpi_scale: f32,
        icon_cache: &'a mut HashMap<String, Option<AppIconBitmap>>,
        out: Vec<RunningWindow>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if lparam.0 == 0 {
            return BOOL(0);
        }
        // SAFETY: `lparam` points to `Collect` on `enumerate_taskbar_windows`'s stack.
        let ctx = unsafe { &mut *(lparam.0 as *mut Collect<'_>) };

        // SAFETY: read-only window visibility check.
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        // SAFETY: querying window owner PID.
        let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
        if pid == 0 || pid == ctx.my_pid {
            return BOOL(1);
        }

        // SAFETY: querying extended window style.
        let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
        let is_tool = (ex & WS_EX_TOOLWINDOW.0) != 0;
        let is_app = (ex & WS_EX_APPWINDOW.0) != 0;
        if is_tool && !is_app {
            return BOOL(1);
        }
        // SAFETY: querying owner window.
        let has_owner = unsafe { GetWindow(hwnd, GW_OWNER) }.is_ok_and(|o| !o.0.is_null());
        if has_owner && !is_app {
            return BOOL(1);
        }

        // Skip cloaked UWP / virtual-desktop background windows.
        let mut cloaked: u32 = 0;
        // SAFETY: `cloaked` is a valid 4-byte out buffer matching `DWMWA_CLOAKED`.
        let dwm_ok = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast(),
                u32::try_from(size_of::<u32>()).unwrap_or(4),
            )
        }
        .is_ok();
        if dwm_ok && cloaked != 0 {
            return BOOL(1);
        }

        // Skip Explorer's desktop / taskbar shell surfaces.
        let mut cls_buf = [0u16; 64];
        // SAFETY: `cls_buf` is writable.
        let cls_len = unsafe { GetClassNameW(hwnd, &mut cls_buf) };
        if cls_len > 0 {
            let cls = String::from_utf16_lossy(&cls_buf[..cls_len as usize]);
            if matches!(
                cls.as_str(),
                "Progman"
                    | "WorkerW"
                    | "Shell_TrayWnd"
                    | "Shell_SecondaryTrayWnd"
                    | "Windows.UI.Core.CoreWindow"
            ) {
                return BOOL(1);
            }
        }

        let mut title_buf = [0u16; 256];
        // SAFETY: `title_buf` is writable for 256 UTF-16 code units.
        let tlen = unsafe { GetWindowTextW(hwnd, &mut title_buf) };
        if tlen <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&title_buf[..tlen as usize]);
        let exe_path =
            arke_shellguard::win::procs::process_identity(pid).map_or_else(String::new, |(_, p)| p);
        let app_name = if exe_path.is_empty() {
            title.clone()
        } else {
            crate::taskbar::model::friendly_name_from_path(&exe_path)
        };
        // SAFETY: read-only iconic check.
        let minimized = unsafe { IsIconic(hwnd) }.as_bool();

        // High-DPI icon strategy (RustyFiles `iconload.rs` + Arke `file_icon`):
        // Prefer 64x64 `IShellItemImageFactory` on `exe_path` first (crisp at 100%-200% DPI!),
        // falling back to the window's `WM_GETICON(ICON_BIG)` / class icon.
        let cache_key = if exe_path.is_empty() {
            format!("hwnd:{:x}", hwnd.0 as isize)
        } else {
            exe_path.to_ascii_lowercase()
        };
        let icon = if let Some(cached) = ctx.icon_cache.get(&cache_key) {
            cached.clone()
        } else {
            let loaded = (!exe_path.is_empty())
                .then(|| {
                    load_crisp_icon_bitmap(
                        Path::new(&exe_path),
                        TASKBAR_ICON_LOGICAL_PX,
                        ctx.dpi_scale,
                    )
                })
                .flatten()
                .or_else(|| extract_window_icon_hires(hwnd, ctx.dpi_scale));
            ctx.icon_cache.insert(cache_key, loaded.clone());
            loaded
        };

        ctx.out.push(RunningWindow {
            hwnd: hwnd.0 as isize,
            title,
            exe_path,
            app_name,
            active: hwnd == ctx.fg,
            minimized,
            icon,
        });
        BOOL(1)
    }

    // SAFETY: read-only foreground window query.
    let fg = unsafe { GetForegroundWindow() };
    let mut ctx = Collect {
        my_pid: std::process::id(),
        fg,
        dpi_scale,
        icon_cache,
        out: Vec::new(),
    };
    let ptr = (&raw mut ctx) as isize;
    // SAFETY: `ctx` outlives `EnumWindows` and `enum_proc` never panics.
    let _ = unsafe { EnumWindows(Some(enum_proc), LPARAM(ptr)) };
    ctx.out
}

#[cfg(windows)]
fn extract_window_icon_hires(
    hwnd: windows::Win32::Foundation::HWND,
    dpi_scale: f32,
) -> Option<AppIconBitmap> {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        GCLP_HICON, GCLP_HICONSM, GetClassLongPtrW, HICON, ICON_BIG, ICON_SMALL, ICON_SMALL2,
        SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_GETICON,
    };

    let mut raw_icon: usize = 0;
    for kind in [ICON_BIG, ICON_SMALL2, ICON_SMALL] {
        let mut res: usize = 0;
        // SAFETY: bounded 40 ms timeout so a hung foreign window never blocks enumeration.
        let ok = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(kind as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                40,
                Some(&raw mut res),
            )
        };
        if ok.0 != 0 && res != 0 {
            raw_icon = res;
            break;
        }
    }
    if raw_icon == 0 {
        // SAFETY: reading window class large icon handle.
        raw_icon = unsafe { GetClassLongPtrW(hwnd, GCLP_HICON) };
    }
    if raw_icon == 0 {
        // SAFETY: reading window class small icon handle.
        raw_icon = unsafe { GetClassLongPtrW(hwnd, GCLP_HICONSM) };
    }
    if raw_icon == 0 {
        return None;
    }
    let hicon = HICON(raw_icon as *mut core::ffi::c_void);
    let target_px = (TASKBAR_ICON_LOGICAL_PX * dpi_scale.max(1.0))
        .round()
        .clamp(16.0, 128.0) as u32;
    let fetch_edge = i32::try_from(target_px.saturating_mul(2).clamp(48, 128)).unwrap_or(64);
    let frame = crate::tray::host::hicon_to_rgba_sized(hicon, fetch_edge, 0)?;
    let out = resample_icon_lanczos(
        AppIconBitmap {
            width: frame.width,
            height: frame.height,
            rgba: frame.rgba,
        },
        target_px,
    );
    (!out.rgba.is_empty()).then_some(out)
}
