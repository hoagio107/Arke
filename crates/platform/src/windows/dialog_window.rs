// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Win32 window ownership, monitor, topmost, and foreground helpers for Arke's Open / Save picker
//! window.

use core::ffi::c_void;

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GWLP_HWNDPARENT, GetAncestor,
    GetForegroundWindow, GetWindow, GetWindowLongPtrW, GetWindowThreadProcessId, HWND_NOTOPMOST,
    HWND_TOP, HWND_TOPMOST, IsWindow, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, WS_EX_TOPMOST,
};

use crate::types::WindowRef;

const fn raw_hwnd(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

/// Sets `owner` as the Win32 owner of `window` so the picker stays above the calling app's window.
pub fn set_owner(window: WindowRef, owner: isize) {
    if owner == 0 {
        return;
    }
    let hwnd = raw_hwnd(window.raw());
    // SAFETY: `hwnd` is Arke's own picker window; `GWLP_HWNDPARENT` sets its Win32 owner.
    let _ = unsafe { SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, owner) };
}

/// Whether `owner` (or any root/owner ancestor of it) has the `WS_EX_TOPMOST` style.
pub fn owner_is_topmost(owner: isize) -> bool {
    if owner == 0 {
        return false;
    }
    let mut cur = raw_hwnd(owner);
    for _ in 0..8 {
        if cur.0.is_null() {
            break;
        }
        // SAFETY: `cur` is a candidate HWND queried for its extended style.
        let style = unsafe { GetWindowLongPtrW(cur, GWL_EXSTYLE) } as u32;
        if style & WS_EX_TOPMOST.0 != 0 {
            return true;
        }
        // SAFETY: walks up to the root window of `cur`.
        let root = unsafe { GetAncestor(cur, GA_ROOT) };
        if !root.0.is_null() && root != cur {
            cur = root;
            continue;
        }
        // SAFETY: walks to the Win32 owner window of `cur`.
        let next = unsafe { GetWindow(cur, GW_OWNER) }.unwrap_or_default();
        if next == cur {
            break;
        }
        cur = next;
    }
    false
}

/// Marks or clears `WS_EX_TOPMOST` on `window`.
pub fn set_topmost(window: WindowRef, topmost: bool) {
    let hwnd = raw_hwnd(window.raw());
    let after = if topmost {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    // SAFETY: repositions Arke's own picker window in Z-order only.
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            Some(after),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
    };
}

/// Whether `hwnd` still names an existing Win32 window.
pub fn window_exists(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    // SAFETY: `IsWindow` safely validates any HWND value.
    unsafe { IsWindow(Some(raw_hwnd(hwnd))) }.as_bool()
}

/// Re-enables `hwnd` (safety net if the calling app's modal call aborted after disabling its owner).
pub fn enable_window(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    // SAFETY: re-enables the calling app's window.
    let _ = unsafe { EnableWindow(raw_hwnd(hwnd), true) };
}

/// Hands foreground focus back to the root window of `owner` right before answering the pipe.
pub fn hand_foreground(owner: isize) -> bool {
    if owner == 0 {
        return false;
    }
    let hwnd = raw_hwnd(owner);
    // SAFETY: resolves the top-level root window of `owner`.
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    let target = if root.0.is_null() { hwnd } else { root };
    // SAFETY: restores foreground focus to the calling application.
    unsafe { SetForegroundWindow(target) }.as_bool()
}

/// Monitor handle (`HMONITOR as u64`) containing `hwnd`, matching GPUI's `DisplayId`.
pub fn monitor_of_window(hwnd: isize) -> Option<u64> {
    if hwnd == 0 || !window_exists(hwnd) {
        return None;
    }
    // SAFETY: `hwnd` was verified via `IsWindow` above.
    let monitor = unsafe { MonitorFromWindow(raw_hwnd(hwnd), MONITOR_DEFAULTTONEAREST) };
    (!monitor.0.is_null()).then_some(monitor.0 as usize as u64)
}

/// Raises `window` to the top of its Z-order band (run off the UI thread so a hung owner cannot
/// stall Arke).
pub fn raise_above_owner(window: WindowRef) {
    let hwnd = raw_hwnd(window.raw());
    // SAFETY: raises Arke's own picker window without moving or resizing it.
    let _ = unsafe { SetWindowPos(hwnd, Some(HWND_TOP), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE) };
    // SAFETY: brings Arke's own picker window to the top.
    let _ = unsafe { BringWindowToTop(hwnd) };
}

/// Whether `window` is currently the foreground window.
pub fn is_foreground(window: WindowRef) -> bool {
    // SAFETY: plain Win32 query.
    let front = unsafe { GetForegroundWindow() };
    front == raw_hwnd(window.raw())
}

/// Whether any window owned by this Arke process is currently in the foreground.
pub fn app_in_foreground() -> bool {
    // SAFETY: plain Win32 query.
    let front = unsafe { GetForegroundWindow() };
    if front.0.is_null() {
        return false;
    }
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out pointer.
    unsafe { GetWindowThreadProcessId(front, Some(&raw mut pid)) };
    // SAFETY: plain Win32 query.
    let me = unsafe { GetCurrentProcessId() };
    pid == me
}
