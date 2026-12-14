//! Platform OS boundary for `arke-shellguard`.
//!
//! Real Win32 calls live in `win/*` under `#[cfg(windows)]`; non-Windows builds expose lightweight
//! stubs so the full workspace compiles and passes `clippy --all-targets -D warnings` on Linux CI.

#[cfg(windows)]
pub mod hotkey;
#[cfg(windows)]
pub mod procs;
#[cfg(windows)]
pub mod registry;
#[cfg(windows)]
pub mod taskbar;

/// Non-Windows stubs keeping the crate portable for workspace Linux CI checks.
#[cfg(not(windows))]
pub mod stub {
    use std::io;

    use crate::tbwork::MonitorWorkArea;

    /// Always returns `None` outside Windows.
    #[must_use]
    pub fn read_hkcu_shell() -> Option<String> {
        None
    }

    /// Always returns `Ok(())` outside Windows.
    pub fn clear_hkcu_shell() -> io::Result<()> {
        Ok(())
    }

    /// Always returns `0` outside Windows.
    #[must_use]
    pub const fn shell_window_hwnd() -> isize {
        0
    }

    /// Always returns `0` outside Windows.
    #[must_use]
    pub const fn taskbar_window_hwnd() -> isize {
        0
    }

    /// Always returns `None` outside Windows.
    #[must_use]
    pub const fn get_minimized_arrange() -> Option<i32> {
        None
    }

    /// Always returns an empty vector outside Windows.
    #[must_use]
    pub fn monitor_work_areas() -> Vec<MonitorWorkArea> {
        Vec::new()
    }

    /// Always returns `true` outside Windows (no-op).
    #[must_use]
    pub const fn restore_desktop_state_now() -> bool {
        true
    }
}
