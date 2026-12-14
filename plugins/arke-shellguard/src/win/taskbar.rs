//! Win32 taskbar enumeration, show/hide, auto-hide (`ABM_GETSTATE`/`ABM_SETSTATE`), monitor work
//! area (`SPI_SETWORKAREA` without `SPIF_UPDATEINIFILE`), and minimized metrics (`ARW_HIDE`).

use std::io;
use std::path::PathBuf;

use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::Shell::{ABM_GETSTATE, ABM_SETSTATE, APPBARDATA, SHAppBarMessage};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowThreadProcessId, IsWindow, IsWindowVisible,
    MINIMIZEDMETRICS, SPI_GETMINIMIZEDMETRICS, SPI_SETMINIMIZEDMETRICS, SPI_SETWORKAREA,
    SPIF_SENDCHANGE, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SetWindowPos, SystemParametersInfoW,
};
use windows::core::BOOL;

use crate::machine::Millis;
use crate::paths;
use crate::statefile::{self, ShellStateFile};
use crate::tbctl::HideWorld;
use crate::tbmodel::{self, TaskbarCandidate};
use crate::tbwork::{MonitorWorkArea, Rect};
use crate::win::procs;

const MONITORINFOF_PRIMARY: u32 = 1;

/// Inspects a single Win32 `HWND` and returns its live [`TaskbarCandidate`] metadata.
#[must_use]
pub fn inspect_hwnd(raw_hwnd: isize) -> Option<TaskbarCandidate> {
    if raw_hwnd == 0 {
        return None;
    }
    let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
    // SAFETY: `IsWindow` safely validates an arbitrary `HWND`.
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return None;
    }

    let mut class_buf = [0u16; 128];
    // SAFETY: `hwnd` is a valid window handle and `class_buf` is a writable slice.
    let len = unsafe { GetClassNameW(hwnd, &mut class_buf) };
    if len <= 0 {
        return None;
    }
    let class = String::from_utf16_lossy(&class_buf[..len as usize]);

    let mut pid = 0u32;
    // SAFETY: `hwnd` is valid and `pid` is a valid out-pointer.
    let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    let (start_time_100ns, exe_path) = procs::process_identity(pid).unwrap_or((0, String::new()));

    // SAFETY: `hwnd` is a valid window handle.
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    Some(TaskbarCandidate {
        hwnd: raw_hwnd,
        class,
        pid,
        start_time_100ns,
        exe_path,
        visible,
    })
}

/// Enumerates all top-level windows whose class is `Shell_TrayWnd` or `Shell_SecondaryTrayWnd`.
#[must_use]
pub fn find_taskbars() -> Vec<TaskbarCandidate> {
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if lparam.0 == 0 {
            return BOOL(0);
        }
        // SAFETY: `lparam` points to the `Vec<TaskbarCandidate>` owned by `find_taskbars` on the
        // calling stack for the duration of `EnumWindows`.
        let list = unsafe { &mut *(lparam.0 as *mut Vec<TaskbarCandidate>) };
        let mut class_buf = [0u16; 64];
        // SAFETY: `hwnd` was supplied by `EnumWindows` and `class_buf` is writable.
        let len = unsafe { GetClassNameW(hwnd, &mut class_buf) };
        if len > 0 {
            let class = String::from_utf16_lossy(&class_buf[..len as usize]);
            if tbmodel::is_taskbar_class(&class)
                && let Some(candidate) = inspect_hwnd(hwnd.0 as isize)
            {
                list.push(candidate);
            }
        }
        BOOL(1)
    }

    let mut out: Vec<TaskbarCandidate> = Vec::new();
    let ptr = (&raw mut out) as isize;
    // SAFETY: `enum_proc` is `extern "system"`, never panics, and `out` outlives `EnumWindows`.
    let _ = unsafe { EnumWindows(Some(enum_proc), LPARAM(ptr)) };
    out
}

/// Enumerates all active display monitors with full bounds and work areas.
#[must_use]
pub fn monitor_work_areas() -> Vec<MonitorWorkArea> {
    unsafe extern "system" fn enum_mon(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        if lparam.0 == 0 {
            return BOOL(0);
        }
        // SAFETY: `lparam` points to the `Vec<MonitorWorkArea>` on the caller's stack.
        let list = unsafe { &mut *(lparam.0 as *mut Vec<MonitorWorkArea>) };
        let mut info = MONITORINFOEXW {
            monitorInfo: MONITORINFO {
                cbSize: u32::try_from(size_of::<MONITORINFOEXW>()).unwrap_or(0),
                ..Default::default()
            },
            ..Default::default()
        };
        let base_ptr = (&raw mut info).cast::<MONITORINFO>();
        // SAFETY: `info.monitorInfo.cbSize` is initialized to `size_of::<MONITORINFOEXW>()`.
        let ok = unsafe { GetMonitorInfoW(hmon, base_ptr) }.as_bool();
        if ok {
            let end = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let device = String::from_utf16_lossy(&info.szDevice[..end]);
            let rc_m = info.monitorInfo.rcMonitor;
            let rc_w = info.monitorInfo.rcWork;
            list.push(MonitorWorkArea {
                device,
                bounds: Rect {
                    left: rc_m.left,
                    top: rc_m.top,
                    right: rc_m.right,
                    bottom: rc_m.bottom,
                },
                work: Rect {
                    left: rc_w.left,
                    top: rc_w.top,
                    right: rc_w.right,
                    bottom: rc_w.bottom,
                },
                primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
            });
        }
        BOOL(1)
    }

    let mut out: Vec<MonitorWorkArea> = Vec::new();
    let ptr = (&raw mut out) as isize;
    // SAFETY: `enum_mon` is `extern "system"`, never panics, and `out` outlives the call.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(enum_mon), LPARAM(ptr)) };
    out
}

/// Queries Explorer's taskbar auto-hide state (`ABM_GETSTATE`).
#[must_use]
pub fn get_autohide_state() -> Option<u32> {
    let mut appbar = APPBARDATA {
        cbSize: u32::try_from(size_of::<APPBARDATA>()).unwrap_or(0),
        ..Default::default()
    };
    // SAFETY: `appbar.cbSize` is initialized to `size_of::<APPBARDATA>()`.
    let state = unsafe { SHAppBarMessage(ABM_GETSTATE, &raw mut appbar) };
    u32::try_from(state).ok()
}

/// Sets Explorer's taskbar auto-hide state (`ABM_SETSTATE`).
pub fn set_autohide_state(state: u32) -> io::Result<()> {
    let mut appbar = APPBARDATA {
        cbSize: u32::try_from(size_of::<APPBARDATA>()).unwrap_or(0),
        lParam: LPARAM(isize::try_from(state).unwrap_or(0)),
        ..Default::default()
    };
    // SAFETY: `appbar.cbSize` is initialized to `size_of::<APPBARDATA>()`.
    let _ = unsafe { SHAppBarMessage(ABM_SETSTATE, &raw mut appbar) };
    Ok(())
}

/// Hides one window via `SetWindowPos(..., SWP_HIDEWINDOW)`.
pub fn hide_window(raw_hwnd: isize) -> io::Result<()> {
    let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_HIDEWINDOW;
    // SAFETY: `SetWindowPos` validates `hwnd` and performs no pointer dereferences here.
    unsafe { SetWindowPos(hwnd, None, 0, 0, 0, 0, flags) }.map_err(io::Error::other)
}

/// Shows one window via `SetWindowPos(..., SWP_SHOWWINDOW)`.
pub fn show_window(raw_hwnd: isize) -> io::Result<()> {
    let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW;
    // SAFETY: `SetWindowPos` validates `hwnd` and performs no pointer dereferences here.
    unsafe { SetWindowPos(hwnd, None, 0, 0, 0, 0, flags) }.map_err(io::Error::other)
}

/// Updates a monitor's work area without persisting it into the user profile (`SPIF_SENDCHANGE`
/// only, never `SPIF_UPDATEINIFILE`).
pub fn set_work_area(rect: Rect) -> io::Result<()> {
    let mut rc = RECT {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    };
    // SAFETY: `rc` is a valid `RECT` for the duration of `SystemParametersInfoW`.
    unsafe {
        SystemParametersInfoW(
            SPI_SETWORKAREA,
            0,
            Some((&raw mut rc).cast()),
            SPIF_SENDCHANGE,
        )
    }
    .map_err(io::Error::other)
}

/// Reads `MINIMIZEDMETRICS.iArrange`.
#[must_use]
pub fn get_minimized_arrange() -> Option<i32> {
    let size = u32::try_from(size_of::<MINIMIZEDMETRICS>()).unwrap_or(0);
    let mut mm = MINIMIZEDMETRICS {
        cbSize: size,
        ..Default::default()
    };
    // SAFETY: `mm.cbSize` equals `size_of::<MINIMIZEDMETRICS>()` and `mm` is writable.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETMINIMIZEDMETRICS,
            size,
            Some((&raw mut mm).cast()),
            windows::Win32::UI::WindowsAndMessaging::SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();
    ok.then_some(mm.iArrange.0)
}

/// Sets `MINIMIZEDMETRICS.iArrange` in-session only (no `SPIF_UPDATEINIFILE`).
pub fn set_minimized_arrange(arrange: i32) -> io::Result<()> {
    let size = u32::try_from(size_of::<MINIMIZEDMETRICS>()).unwrap_or(0);
    let mut mm = MINIMIZEDMETRICS {
        cbSize: size,
        ..Default::default()
    };
    // SAFETY: `mm.cbSize` equals `size_of::<MINIMIZEDMETRICS>()` and `mm` is writable.
    unsafe {
        SystemParametersInfoW(
            SPI_GETMINIMIZEDMETRICS,
            size,
            Some((&raw mut mm).cast()),
            windows::Win32::UI::WindowsAndMessaging::SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .map_err(io::Error::other)?;
    mm.iArrange = windows::Win32::UI::WindowsAndMessaging::MINIMIZEDMETRICS_ARRANGE(arrange);
    // SAFETY: `mm` is a valid `MINIMIZEDMETRICS` struct for the duration of the call.
    unsafe {
        SystemParametersInfoW(
            SPI_SETMINIMIZEDMETRICS,
            size,
            Some((&raw mut mm).cast()),
            SPIF_SENDCHANGE,
        )
    }
    .map_err(io::Error::other)
}

/// Real Windows implementation of [`HideWorld`].
pub struct WinHideWorld {
    state_path: PathBuf,
    guard_alive: bool,
}

impl WinHideWorld {
    /// Creates a [`WinHideWorld`] backed by `state_path` (or the default per-user state file).
    #[must_use]
    pub fn new(guard_alive: bool) -> Option<Self> {
        let state_path = paths::state_file_path()?;
        Some(Self {
            state_path,
            guard_alive,
        })
    }

    /// Creates a [`WinHideWorld`] pointing at an explicit `state_path`.
    #[must_use]
    pub fn with_path(state_path: PathBuf, guard_alive: bool) -> Self {
        Self {
            state_path,
            guard_alive,
        }
    }
}

impl HideWorld for WinHideWorld {
    fn windows_dir(&self) -> String {
        procs::windows_dir()
    }
    fn now_ms(&self) -> Millis {
        procs::now_ms()
    }
    fn is_guard_alive(&self) -> bool {
        self.guard_alive
    }
    fn find_taskbars(&self) -> Vec<TaskbarCandidate> {
        find_taskbars()
    }
    fn inspect_hwnd(&self, hwnd: isize) -> Option<TaskbarCandidate> {
        inspect_hwnd(hwnd)
    }
    fn monitor_work_areas(&self) -> Vec<MonitorWorkArea> {
        monitor_work_areas()
    }
    fn get_autohide_state(&self) -> Option<u32> {
        get_autohide_state()
    }
    fn set_autohide_state(&mut self, state: u32) -> io::Result<()> {
        set_autohide_state(state)
    }
    fn hide_window(&mut self, hwnd: isize) -> io::Result<()> {
        hide_window(hwnd)
    }
    fn show_window(&mut self, hwnd: isize) -> io::Result<()> {
        show_window(hwnd)
    }
    fn set_work_area(&mut self, rect: Rect) -> io::Result<()> {
        set_work_area(rect)
    }
    fn get_minimized_arrange(&self) -> Option<i32> {
        get_minimized_arrange()
    }
    fn set_minimized_arrange(&mut self, arrange: i32) -> io::Result<()> {
        set_minimized_arrange(arrange)
    }
    fn load_state(&self) -> io::Result<ShellStateFile> {
        statefile::load(&self.state_path)
    }
    fn save_state(&mut self, state: &ShellStateFile) -> io::Result<()> {
        statefile::save(&self.state_path, state)
    }
}
