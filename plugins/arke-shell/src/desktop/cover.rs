//! Per-monitor borderless Desktop Cover HWND geometry & z-order locking.
//!
//! Implements RustyFiles' `shell-host.md` invariants:
//! - Cover height is strictly `monitor_height - 1` px (`tbwork::desktop_cover_rect`) so Windows
//!   DWM never classifies the desktop surface as an exclusive fullscreen application.
//! - Stamps `SetPropW(hwnd, "arke.DesktopCover", 1)` for deterministic self-identification.
//! - Subclasses the HWND to lock exact monitor rect and bottom z-order via
//!   `WM_WINDOWPOSCHANGING`, `WM_GETMINMAXINFO`, and `WM_NCCALCSIZE` so clicking the desktop
//!   never raises it above normal application windows.

use arke_shellguard::tbwork::{self, Rect};

/// Window property marker stamped on every Arke Desktop Cover HWND.
#[cfg(windows)]
const COVER_PROP_NAME: &str = "arke.DesktopCover";

/// Computes the exact `height - 1` px Desktop Cover rectangle for a monitor's full `bounds`.
#[must_use]
pub(crate) fn cover_rect_for_monitor(bounds: Rect) -> Rect {
    tbwork::desktop_cover_rect(bounds)
}

/// Applies borderless Desktop Cover styles, stamps `arke.DesktopCover`, pins z-order right above
/// `Progman`/`WorkerW` (or `HWND_BOTTOM` when Explorer is absent), and locks rect/z-order via
/// window subclassing.
pub(crate) fn attach_desktop_cover(hwnd_raw: isize, monitor_bounds: Rect) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            GWL_EXSTYLE, GWL_STYLE, GetWindowLongPtrW, HWND_BOTTOM, SWP_FRAMECHANGED,
            SWP_NOACTIVATE, SWP_SHOWWINDOW, SetPropW, SetWindowLongPtrW, SetWindowPos, WS_CAPTION,
            WS_CLIPSIBLINGS, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
            WS_THICKFRAME,
        };
        use windows::core::PCWSTR;

        let rect = cover_rect_for_monitor(monitor_bounds);
        if hwnd_raw == 0 || !rect.is_valid() {
            return;
        }
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);

        let prop_name = arke_core::wide(COVER_PROP_NAME);
        // SAFETY: `prop_name` is NUL-terminated UTF-16 and `hwnd` belongs to our own process.
        let _ = unsafe {
            SetPropW(
                hwnd,
                PCWSTR(prop_name.as_ptr()),
                Some(windows::Win32::Foundation::HANDLE(
                    std::ptr::dangling_mut::<core::ffi::c_void>(),
                )),
            )
        };

        // SAFETY: reading style of our own desktop cover window.
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) }.cast_unsigned();
        let new_style = (style & !(WS_CAPTION.0 as usize) & !(WS_THICKFRAME.0 as usize))
            | (WS_POPUP.0 as usize)
            | (WS_CLIPSIBLINGS.0 as usize);
        // SAFETY: applying borderless popup style to our own desktop cover window.
        let _ = unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, new_style.cast_signed()) };

        // SAFETY: reading extended style of our own desktop cover window.
        let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) }.cast_unsigned();
        let new_ex = (ex & !(WS_EX_APPWINDOW.0 as usize))
            | (WS_EX_TOOLWINDOW.0 as usize)
            | (WS_EX_NOACTIVATE.0 as usize);
        // SAFETY: hiding desktop cover from Alt+Tab and preventing focus theft.
        let _ = unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex.cast_signed()) };

        install_cover_subclass(hwnd, rect);

        let insert_after = desktop_z_anchor().unwrap_or(HWND_BOTTOM);
        // SAFETY: placing our desktop cover at exact `height - 1` px behind normal app windows.
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                Some(insert_after),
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
        let _ = (hwnd_raw, monitor_bounds);
    }
}

/// Finds the window immediately above `Progman` so our Desktop Cover sits directly above
/// Explorer's wallpaper host (below all application windows). Returns `None` in `Shell` mode so
/// callers fall back to `HWND_BOTTOM`.
#[cfg(windows)]
fn desktop_z_anchor() -> Option<windows::Win32::Foundation::HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GW_HWNDPREV, GetWindow};
    use windows::core::w;

    // SAFETY: static NUL-terminated class name; read-only lookup.
    let progman = unsafe { FindWindowW(w!("Progman"), None) }.ok()?;
    if progman.0.is_null() {
        return None;
    }
    // Inserting *after* the window just above `Progman` places us immediately above `Progman`.
    // SAFETY: read-only z-order query.
    let prev = unsafe { GetWindow(progman, GW_HWNDPREV) }.ok()?;
    (!prev.0.is_null()).then_some(prev)
}

#[cfg(windows)]
#[repr(C)]
struct CoverLockState {
    rect: Rect,
}

#[cfg(windows)]
fn install_cover_subclass(hwnd: windows::Win32::Foundation::HWND, rect: Rect) {
    use windows::Win32::UI::Shell::SetWindowSubclass;

    let boxed = Box::new(CoverLockState { rect });
    let data = Box::into_raw(boxed) as usize;
    // SAFETY: `cover_subclass_proc` is `extern "system"`, frees `data` on `WM_NCDESTROY`, and
    // never panics across the FFI boundary.
    let ok = unsafe { SetWindowSubclass(hwnd, Some(cover_subclass_proc), 0x4152_4356, data) };
    if !ok.as_bool() {
        // SAFETY: subclass was not installed so we reclaim `boxed` immediately.
        let _ = unsafe { Box::from_raw(data as *mut CoverLockState) };
    }
}

#[cfg(windows)]
unsafe extern "system" fn cover_subclass_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
    subclass_id: usize,
    ref_data: usize,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_BOTTOM, MINMAXINFO, RemovePropW, SWP_NOZORDER, WINDOWPOS, WM_GETMINMAXINFO,
        WM_NCCALCSIZE, WM_NCDESTROY, WM_WINDOWPOSCHANGING,
    };
    use windows::core::PCWSTR;

    if ref_data != 0 {
        // SAFETY: `ref_data` points to the `CoverLockState` installed above, alive until
        // `WM_NCDESTROY`.
        let lock = unsafe { &*(ref_data as *const CoverLockState) };
        match msg {
            WM_WINDOWPOSCHANGING if lparam.0 != 0 => {
                // SAFETY: `WM_WINDOWPOSCHANGING` supplies a writable `WINDOWPOS` pointer.
                let wp = unsafe { &mut *(lparam.0 as *mut WINDOWPOS) };
                wp.x = lock.rect.left;
                wp.y = lock.rect.top;
                wp.cx = lock.rect.width();
                wp.cy = lock.rect.height();
                // Keep desktop cover pinned below all normal windows whenever z-order changes.
                if (wp.flags.0 & SWP_NOZORDER.0) == 0 {
                    wp.hwndInsertAfter = desktop_z_anchor().unwrap_or(HWND_BOTTOM);
                }
            }
            WM_GETMINMAXINFO if lparam.0 != 0 => {
                // SAFETY: `WM_GETMINMAXINFO` supplies a writable `MINMAXINFO` pointer.
                let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
                mmi.ptMaxSize.x = lock.rect.width();
                mmi.ptMaxSize.y = lock.rect.height();
                mmi.ptMaxTrackSize.x = lock.rect.width();
                mmi.ptMaxTrackSize.y = lock.rect.height();
            }
            WM_NCCALCSIZE if wparam.0 != 0 => {
                return LRESULT(0);
            }
            WM_NCDESTROY => {
                let prop = arke_core::wide(COVER_PROP_NAME);
                // SAFETY: removing our marker property during window teardown.
                let _ = unsafe { RemovePropW(hwnd, PCWSTR(prop.as_ptr())) };
                // SAFETY: removing this subclass before freeing `ref_data`.
                let _ =
                    unsafe { RemoveWindowSubclass(hwnd, Some(cover_subclass_proc), subclass_id) };
                // SAFETY: `ref_data` was created by `Box::into_raw` in `install_cover_subclass`.
                let _ = unsafe { Box::from_raw(ref_data as *mut CoverLockState) };
                // SAFETY: forwarding `WM_NCDESTROY` down the chain.
                return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            }
            _ => {}
        }
    }

    // SAFETY: forwarding unhandled messages to the next subclass / default window proc.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}
