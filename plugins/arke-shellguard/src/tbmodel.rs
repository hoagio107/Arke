//! Pure taskbar window identity model shared by `arke-shell` (hiding) and `arke-shellguard`
//! (restoring).
//!
//! Every window handle is verified against class name, owner PID, process start time (defeating
//! PID reuse), and `%SystemRoot%\explorer.exe` path before hiding or showing so a foreign window
//! is never touched.

use serde::{Deserialize, Serialize};

/// Primary Windows taskbar window class.
pub const PRIMARY_TASKBAR_CLASS: &str = "Shell_TrayWnd";
/// Secondary monitor taskbar window class.
pub const SECONDARY_TASKBAR_CLASS: &str = "Shell_SecondaryTrayWnd";

/// Snapshot of a real taskbar window observed on the desktop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskbarCandidate {
    /// Raw Win32 `HWND` as integer.
    pub hwnd: isize,
    /// Window class name.
    pub class: String,
    /// Owner process id.
    pub pid: u32,
    /// Owner process creation time in 100-ns ticks since 1601 (`0` = unreadable/untrusted).
    pub start_time_100ns: u64,
    /// Full path of the owner process image.
    pub exe_path: String,
    /// Whether the window is currently visible (`IsWindowVisible`).
    pub visible: bool,
}

/// Persisted identity of one taskbar window hidden by Arke Shell.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskbarRecord {
    /// Raw Win32 `HWND` as integer.
    pub hwnd: isize,
    /// Recorded class (`Shell_TrayWnd` or `Shell_SecondaryTrayWnd`).
    pub class: String,
    /// Recorded owner process id.
    pub pid: u32,
    /// Recorded process creation time (must be non-zero).
    pub start_time_100ns: u64,
}

impl TaskbarRecord {
    /// Builds a persisted record from a verified Explorer taskbar candidate.
    #[must_use]
    pub fn from_candidate(c: &TaskbarCandidate) -> Self {
        Self {
            hwnd: c.hwnd,
            class: c.class.clone(),
            pid: c.pid,
            start_time_100ns: c.start_time_100ns,
        }
    }
}

/// Whether `class` names a Windows Explorer taskbar window.
#[must_use]
pub fn is_taskbar_class(class: &str) -> bool {
    class == PRIMARY_TASKBAR_CLASS || class == SECONDARY_TASKBAR_CLASS
}

/// Whether `exe_path` points to `explorer.exe` directly inside `windows_dir` (e.g. `C:\Windows`).
#[must_use]
pub fn is_windows_explorer_exe(exe_path: &str, windows_dir: &str) -> bool {
    let clean_exe = exe_path
        .trim()
        .trim_start_matches(r"\\?\")
        .trim_end_matches(['\\', '/']);
    let clean_win = windows_dir
        .trim()
        .trim_start_matches(r"\\?\")
        .trim_end_matches(['\\', '/']);
    if clean_exe.is_empty() || clean_win.is_empty() {
        return false;
    }
    let expected = format!(r"{clean_win}\explorer.exe");
    clean_exe.eq_ignore_ascii_case(&expected)
}

/// Returns `true` only when `candidate` is a genuine, currently visible Explorer taskbar window
/// with a readable creation timestamp.
#[must_use]
pub fn can_hide(candidate: &TaskbarCandidate, windows_dir: &str) -> bool {
    candidate.hwnd != 0
        && candidate.visible
        && candidate.pid != 0
        && candidate.start_time_100ns != 0
        && is_taskbar_class(&candidate.class)
        && is_windows_explorer_exe(&candidate.exe_path, windows_dir)
}

/// Returns `true` only when `live` still matches every identity field of `recorded` AND belongs
/// to Windows' genuine `explorer.exe`. Any mismatch (reused HWND, reused PID, unreadable start
/// time, foreign process) causes the window to be treated as foreign and left alone.
#[must_use]
pub fn matches_recorded(
    recorded: &TaskbarRecord,
    live: &TaskbarCandidate,
    windows_dir: &str,
) -> bool {
    recorded.hwnd != 0
        && recorded.start_time_100ns != 0
        && live.hwnd == recorded.hwnd
        && live.pid == recorded.pid
        && live.start_time_100ns == recorded.start_time_100ns
        && live.class == recorded.class
        && is_taskbar_class(&live.class)
        && is_windows_explorer_exe(&live.exe_path, windows_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_candidate() -> TaskbarCandidate {
        TaskbarCandidate {
            hwnd: 0x10020,
            class: PRIMARY_TASKBAR_CLASS.to_owned(),
            pid: 4200,
            start_time_100ns: 133_000_000_000_000_000,
            exe_path: r"C:\Windows\explorer.exe".to_owned(),
            visible: true,
        }
    }

    #[test]
    fn validates_genuine_explorer_taskbar_only() {
        let c = sample_candidate();
        assert!(can_hide(&c, r"C:\Windows"));

        let mut hidden = c.clone();
        hidden.visible = false;
        assert!(!can_hide(&hidden, r"C:\Windows"));

        let mut spoofed = c.clone();
        spoofed.exe_path = r"C:\Temp\explorer.exe".to_owned();
        assert!(!can_hide(&spoofed, r"C:\Windows"));

        let mut no_time = c.clone();
        no_time.start_time_100ns = 0;
        assert!(!can_hide(&no_time, r"C:\Windows"));

        let mut foreign_class = c;
        foreign_class.class = "Chrome_WidgetWin_1".to_owned();
        assert!(!can_hide(&foreign_class, r"C:\Windows"));
    }

    #[test]
    fn matches_recorded_rejects_reused_pid_with_different_start_time() {
        let c = sample_candidate();
        let rec = TaskbarRecord::from_candidate(&c);
        let mut live = c;
        live.visible = false;
        assert!(matches_recorded(&rec, &live, r"C:\Windows"));

        live.start_time_100ns += 1;
        assert!(!matches_recorded(&rec, &live, r"C:\Windows"));
    }
}
