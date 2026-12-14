//! Win32 process, boot-mode, and Explorer fallback helpers.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetShellWindow, GetSystemMetrics, SM_CLEANBOOT,
};
use windows::core::{Owned, PWSTR, w};

use crate::machine::Millis;

/// Current Unix epoch time in milliseconds.
#[must_use]
pub fn now_ms() -> Millis {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Returns `%SystemRoot%` (defaulting to `C:\Windows`).
#[must_use]
pub fn windows_dir() -> String {
    std::env::var("SystemRoot")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| r"C:\Windows".to_owned())
}

/// Returns `true` when Windows booted into Safe Mode (`SM_CLEANBOOT != 0`).
#[must_use]
pub fn is_safe_mode() -> bool {
    // SAFETY: plain read-only system metric query with no pointers.
    unsafe { GetSystemMetrics(SM_CLEANBOOT) != 0 }
}

/// Returns `true` when either Shift key is currently held down.
#[must_use]
pub fn is_shift_held() -> bool {
    // SAFETY: plain read-only key-state query with no pointers.
    let state = unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) };
    (state.cast_unsigned() & 0x8000) != 0
}

/// Reads `(creation_time_100ns, exe_path)` for process `pid`.
#[must_use]
pub fn process_identity(pid: u32) -> Option<(u64, String)> {
    if pid == 0 {
        return None;
    }
    // SAFETY: read-only process open with limited query rights.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    // SAFETY: `raw` is a newly opened handle owned solely by this scope.
    let handle = unsafe { Owned::new(raw) };

    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `handle` is valid for query and all four FILETIME pointers are valid writable locals.
    let got_times = unsafe {
        GetProcessTimes(
            *handle,
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    }
    .is_ok();
    if !got_times {
        return None;
    }
    let start_100ns =
        (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);

    let mut buf = [0u16; 1024];
    let mut len = u32::try_from(buf.len()).unwrap_or(0);
    // SAFETY: `buf` is writable for `len` UTF-16 code units; `handle` has query access.
    let got_name = unsafe {
        QueryFullProcessImageNameW(
            *handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &raw mut len,
        )
    }
    .is_ok();
    if !got_name || len == 0 {
        return None;
    }
    let exe = String::from_utf16_lossy(&buf[..len as usize]);
    Some((start_100ns, exe))
}

/// Returns `(current_pid, current_start_time_100ns)`.
#[must_use]
pub fn current_process_identity() -> (u32, u64) {
    let pid = std::process::id();
    let start = process_identity(pid).map_or(0, |(t, _)| t);
    (pid, start)
}

/// Returns `GetShellWindow()` as an integer (`0` when no Explorer desktop shell is present).
#[must_use]
pub fn shell_window_hwnd() -> isize {
    // SAFETY: read-only shell window query with no pointers.
    unsafe { GetShellWindow().0 as isize }
}

/// Returns the primary `Shell_TrayWnd` handle as an integer (`0` when absent).
#[must_use]
pub fn taskbar_window_hwnd() -> isize {
    // SAFETY: static NUL-terminated class name; no mutable state.
    unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }.map_or(0, |h| h.0 as isize)
}

/// Starts `%SystemRoot%\explorer.exe` and waits up to `timeout_ms` for `GetShellWindow()` to appear.
pub fn start_explorer_and_wait(timeout_ms: u64) -> bool {
    let exe = PathBuf::from(windows_dir()).join("explorer.exe");
    let spawned = Command::new(&exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok();
    if !spawned {
        return false;
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if shell_window_hwnd() != 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    shell_window_hwnd() != 0
}
