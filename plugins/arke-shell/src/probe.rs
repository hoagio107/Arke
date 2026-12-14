//! Read-only diagnostic probe (`arke-shell --shell-probe`) reporting the live Windows shell
//! environment without mutating any window, registry key, or system metric.

use serde::Serialize;

use arke_shellguard::paths::{self, GUARD_EXE_NAME};
use arke_shellguard::statefile;
use arke_shellguard::tbwork::MonitorWorkArea;

/// JSON report emitted by `arke-shell --shell-probe`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ShellProbeReport {
    /// Detected operating mode: `"beside"` when `GetShellWindow()` exists, `"shell"` otherwise.
    pub(crate) mode: &'static str,
    /// `GetShellWindow()` handle value (`0` when Explorer desktop shell is absent).
    pub(crate) shell_window_hwnd: isize,
    /// Primary `Shell_TrayWnd` handle value (`0` when absent).
    pub(crate) taskbar_window_hwnd: isize,
    /// Current `HKCU\Software\Microsoft\Windows NT\CurrentVersion\Winlogon\Shell` value, if any.
    pub(crate) winlogon_hkcu_shell: Option<String>,
    /// Current `MINIMIZEDMETRICS.iArrange` bitmask.
    pub(crate) minimized_metrics_arrange: Option<i32>,
    /// Active display monitors and their current work areas.
    pub(crate) monitors: Vec<MonitorWorkArea>,
    /// Whether `arke-shellguard.exe` is present alongside `arke-shell.exe`.
    pub(crate) shellguard_present: bool,
    /// Whether `shell-state.json` currently records an unrestored mutation.
    pub(crate) shell_state_pending_restore: bool,
}

/// Collects a completely read-only snapshot of the current desktop/shell environment.
#[must_use]
pub(crate) fn collect() -> ShellProbeReport {
    #[cfg(windows)]
    let (
        shell_window_hwnd,
        taskbar_window_hwnd,
        winlogon_hkcu_shell,
        minimized_metrics_arrange,
        monitors,
    ) = {
        use arke_shellguard::win::{procs, registry, taskbar};
        (
            procs::shell_window_hwnd(),
            procs::taskbar_window_hwnd(),
            registry::read_hkcu_shell(),
            taskbar::get_minimized_arrange(),
            taskbar::monitor_work_areas(),
        )
    };
    #[cfg(not(windows))]
    let (
        shell_window_hwnd,
        taskbar_window_hwnd,
        winlogon_hkcu_shell,
        minimized_metrics_arrange,
        monitors,
    ) = {
        use arke_shellguard::win::stub;
        (
            stub::shell_window_hwnd(),
            stub::taskbar_window_hwnd(),
            stub::read_hkcu_shell(),
            stub::get_minimized_arrange(),
            stub::monitor_work_areas(),
        )
    };

    let mode = if shell_window_hwnd != 0 {
        "beside"
    } else {
        "shell"
    };
    let shellguard_present = paths::sibling_exe(GUARD_EXE_NAME).is_some();
    let shell_state_pending_restore = paths::state_file_path()
        .and_then(|p| statefile::load(&p).ok())
        .is_some_and(|s| s.pending_restore);

    ShellProbeReport {
        mode,
        shell_window_hwnd,
        taskbar_window_hwnd,
        winlogon_hkcu_shell,
        minimized_metrics_arrange,
        monitors,
        shellguard_present,
        shell_state_pending_restore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_serializes_cleanly_without_side_effects() {
        let report = collect();
        assert!(report.mode == "beside" || report.mode == "shell");
        let json = serde_json::to_string(&report).expect("probe report should serialize");
        assert!(json.contains("\"mode\""));
        assert!(json.contains("\"monitors\""));
    }
}
