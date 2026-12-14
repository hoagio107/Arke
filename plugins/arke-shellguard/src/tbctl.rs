//! Crash-safe taskbar hiding and restoration controller.
//!
//! Enforces every RustyFiles safety invariant before touching Explorer's taskbar:
//! 1. Never hides any taskbar unless `arke-shellguard` is verified alive (`is_guard_alive()`).
//! 2. Persists `shell-state.json` atomically **before** hiding any window or modifying work areas.
//! 3. Verifies class name, PID, process creation time, and `%SystemRoot%\explorer.exe` path on
//!    both hide and restore so a reused HWND or foreign process is never touched.
//! 4. Records prior auto-hide (`ABM_GETSTATE`) and work areas (`SPI_SETWORKAREA` without
//!    `SPIF_UPDATEINIFILE`) and restores them cleanly on exit or crash recovery.

use std::io;

use crate::machine::Millis;
use crate::statefile::{STATE_SCHEMA, ShellStateFile};
use crate::tbmodel::{self, TaskbarCandidate, TaskbarRecord};
use crate::tbwork::{self, MonitorWorkArea, Rect};

/// `ABM_SETSTATE` bit enabling Explorer taskbar auto-hide (`ABS_AUTOHIDE`).
pub const ABS_AUTOHIDE: u32 = 0x0000_0001;

/// Summary of a [`TaskbarController::hide_and_claim`] operation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HideOutcome {
    /// Number of genuine Explorer taskbar windows hidden.
    pub hidden_count: usize,
    /// Number of candidate windows skipped (already hidden or failed identity checks).
    pub skipped_count: usize,
    /// Number of monitor work areas updated.
    pub work_areas_updated: usize,
}

/// Summary of a [`TaskbarController::restore_all`] operation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoreOutcome {
    /// Number of verified Explorer taskbar windows made visible again.
    pub restored_taskbars: usize,
    /// Number of recorded HWNDs skipped because the live window no longer matched identity.
    pub skipped_foreign: usize,
    /// Number of monitor work areas restored.
    pub restored_work_areas: usize,
    /// Whether taskbar auto-hide state was restored.
    pub restored_autohide: bool,
    /// Whether minimized window metrics (`MINIMIZEDMETRICS.iArrange`) were restored.
    pub restored_minimized: bool,
}

/// OS abstraction for [`TaskbarController`], implemented by real Win32 calls in [`crate::win`]
/// and by an in-memory fake world in unit tests.
pub trait HideWorld {
    /// Returns `%SystemRoot%` (e.g. `C:\Windows`).
    fn windows_dir(&self) -> String;
    /// Current wall-clock time in Unix milliseconds.
    fn now_ms(&self) -> Millis;
    /// Returns `true` only when `arke-shellguard` is running and responsive for this session.
    fn is_guard_alive(&self) -> bool;
    /// Enumerates top-level Explorer taskbar candidates (`Shell_TrayWnd`, `Shell_SecondaryTrayWnd`).
    fn find_taskbars(&self) -> Vec<TaskbarCandidate>;
    /// Inspects the live identity of a single window handle (`None` if destroyed/unreadable).
    fn inspect_hwnd(&self, hwnd: isize) -> Option<TaskbarCandidate>;
    /// Enumerates current display monitor bounds and work areas.
    fn monitor_work_areas(&self) -> Vec<MonitorWorkArea>;
    /// Queries Explorer's `ABM_GETSTATE` bitmask.
    fn get_autohide_state(&self) -> Option<u32>;
    /// Applies Explorer's `ABM_SETSTATE` bitmask.
    fn set_autohide_state(&mut self, state: u32) -> io::Result<()>;
    /// Hides one verified taskbar window (`SWP_HIDEWINDOW`).
    fn hide_window(&mut self, hwnd: isize) -> io::Result<()>;
    /// Shows one verified taskbar window (`SWP_SHOWWINDOW`).
    fn show_window(&mut self, hwnd: isize) -> io::Result<()>;
    /// Updates one monitor's work area (`SPI_SETWORKAREA` without `SPIF_UPDATEINIFILE`).
    fn set_work_area(&mut self, rect: Rect) -> io::Result<()>;
    /// Reads current `MINIMIZEDMETRICS.iArrange`.
    fn get_minimized_arrange(&self) -> Option<i32>;
    /// Writes `MINIMIZEDMETRICS.iArrange` (without `SPIF_UPDATEINIFILE`).
    fn set_minimized_arrange(&mut self, arrange: i32) -> io::Result<()>;
    /// Loads `shell-state.json`.
    fn load_state(&self) -> io::Result<ShellStateFile>;
    /// Atomically writes `shell-state.json`.
    fn save_state(&mut self, state: &ShellStateFile) -> io::Result<()>;
}

/// Stateless coordinator enforcing crash-safe hide/restore ordering on a [`HideWorld`].
pub struct TaskbarController;

impl TaskbarController {
    /// Persists current desktop state, hides verified Explorer taskbars, enables Explorer
    /// auto-hide while hidden, and claims the bottom strip of each monitor for Arke's taskbar.
    ///
    /// Refuses with [`io::ErrorKind::PermissionDenied`] if `world.is_guard_alive()` is `false`.
    pub fn hide_and_claim(
        world: &mut impl HideWorld,
        host_pid: u32,
        host_start_time_100ns: u64,
        bar_height_px: i32,
    ) -> io::Result<HideOutcome> {
        if !world.is_guard_alive() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to hide Windows taskbar while arke-shellguard is not running",
            ));
        }

        let win_dir = world.windows_dir();
        let candidates = world.find_taskbars();
        let mut to_hide = Vec::new();
        let mut skipped_count = 0usize;
        for c in candidates {
            if tbmodel::can_hide(&c, &win_dir) {
                to_hide.push(c);
            } else {
                skipped_count += 1;
            }
        }

        let monitors = world.monitor_work_areas();
        let autohide_before = world.get_autohide_state();

        let mut state = world.load_state().unwrap_or_default();
        state.schema = STATE_SCHEMA;
        state.host_pid = host_pid;
        state.host_start_time_100ns = host_start_time_100ns;
        state.updated_ms = world.now_ms();
        state.pending_restore = true;
        if state.hidden_taskbars.is_empty() {
            state.hidden_taskbars = to_hide.iter().map(TaskbarRecord::from_candidate).collect();
        } else {
            for c in &to_hide {
                if !state.hidden_taskbars.iter().any(|r| r.hwnd == c.hwnd) {
                    state.hidden_taskbars.push(TaskbarRecord::from_candidate(c));
                }
            }
        }
        if state.original_work_areas.is_empty() {
            state.original_work_areas.clone_from(&monitors);
        }
        if state.autohide_before.is_none() {
            state.autohide_before = autohide_before;
        }

        // Write restoration record BEFORE performing any desktop mutation.
        world.save_state(&state)?;

        if let Some(prev) = autohide_before
            && (prev & ABS_AUTOHIDE) == 0
        {
            let _ = world.set_autohide_state(prev | ABS_AUTOHIDE);
        }

        let mut hidden_count = 0usize;
        for c in &to_hide {
            if world.hide_window(c.hwnd).is_ok() {
                hidden_count += 1;
            }
        }

        let mut work_areas_updated = 0usize;
        for m in &monitors {
            let claimed = tbwork::claim_bottom_strip(m, bar_height_px);
            if claimed.is_valid() && world.set_work_area(claimed).is_ok() {
                work_areas_updated += 1;
            }
        }

        Ok(HideOutcome {
            hidden_count,
            skipped_count,
            work_areas_updated,
        })
    }

    /// Restores every taskbar window, auto-hide bitmask, monitor work area, and minimized-metrics
    /// setting recorded in `shell-state.json`, then marks the state clean.
    pub fn restore_all(world: &mut impl HideWorld) -> io::Result<RestoreOutcome> {
        let mut state = world.load_state()?;
        let nothing_recorded = !state.pending_restore
            && state.hidden_taskbars.is_empty()
            && state.original_work_areas.is_empty()
            && state.autohide_before.is_none()
            && state.minimized_before.is_none();
        if nothing_recorded {
            return Ok(RestoreOutcome::default());
        }

        let win_dir = world.windows_dir();
        let mut outcome = RestoreOutcome::default();

        if let Some(prev_autohide) = state.autohide_before
            && world.set_autohide_state(prev_autohide).is_ok()
        {
            outcome.restored_autohide = true;
        }

        for rec in &state.hidden_taskbars {
            match world.inspect_hwnd(rec.hwnd) {
                Some(live) if tbmodel::matches_recorded(rec, &live, &win_dir) => {
                    if world.show_window(rec.hwnd).is_ok() {
                        outcome.restored_taskbars += 1;
                    }
                }
                _ => {
                    outcome.skipped_foreign += 1;
                }
            }
        }

        for m in &state.original_work_areas {
            if m.work.is_valid() && world.set_work_area(m.work).is_ok() {
                outcome.restored_work_areas += 1;
            }
        }

        if let Some(prev_min) = state.minimized_before
            && world.set_minimized_arrange(prev_min).is_ok()
        {
            outcome.restored_minimized = true;
        }

        state.pending_restore = false;
        state.host_pid = 0;
        state.host_start_time_100ns = 0;
        state.updated_ms = world.now_ms();
        state.hidden_taskbars.clear();
        state.original_work_areas.clear();
        state.autohide_before = None;
        state.minimized_before = None;
        world.save_state(&state)?;

        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tbmodel::{PRIMARY_TASKBAR_CLASS, SECONDARY_TASKBAR_CLASS};

    struct FakeWorld {
        guard_alive: bool,
        now: Millis,
        taskbars: Vec<TaskbarCandidate>,
        monitors: Vec<MonitorWorkArea>,
        autohide: u32,
        minimized: i32,
        state: ShellStateFile,
        ops: Vec<String>,
    }

    impl FakeWorld {
        fn new(guard_alive: bool) -> Self {
            Self {
                guard_alive,
                now: 500_000,
                taskbars: vec![
                    TaskbarCandidate {
                        hwnd: 0x100,
                        class: PRIMARY_TASKBAR_CLASS.to_owned(),
                        pid: 4000,
                        start_time_100ns: 999_001,
                        exe_path: r"C:\Windows\explorer.exe".to_owned(),
                        visible: true,
                    },
                    TaskbarCandidate {
                        hwnd: 0x200,
                        class: SECONDARY_TASKBAR_CLASS.to_owned(),
                        pid: 4000,
                        start_time_100ns: 999_001,
                        exe_path: r"C:\Windows\explorer.exe".to_owned(),
                        visible: true,
                    },
                    TaskbarCandidate {
                        hwnd: 0x300,
                        class: PRIMARY_TASKBAR_CLASS.to_owned(),
                        pid: 5555,
                        start_time_100ns: 111_222,
                        exe_path: r"C:\Temp\explorer.exe".to_owned(),
                        visible: true,
                    },
                ],
                monitors: vec![MonitorWorkArea {
                    device: r"\\.\DISPLAY1".to_owned(),
                    bounds: Rect {
                        left: 0,
                        top: 0,
                        right: 1920,
                        bottom: 1080,
                    },
                    work: Rect {
                        left: 0,
                        top: 0,
                        right: 1920,
                        bottom: 1040,
                    },
                    primary: true,
                }],
                autohide: 0,
                minimized: 0,
                state: ShellStateFile::default(),
                ops: Vec::new(),
            }
        }
    }

    impl HideWorld for FakeWorld {
        fn windows_dir(&self) -> String {
            r"C:\Windows".to_owned()
        }
        fn now_ms(&self) -> Millis {
            self.now
        }
        fn is_guard_alive(&self) -> bool {
            self.guard_alive
        }
        fn find_taskbars(&self) -> Vec<TaskbarCandidate> {
            self.taskbars.clone()
        }
        fn inspect_hwnd(&self, hwnd: isize) -> Option<TaskbarCandidate> {
            self.taskbars.iter().find(|t| t.hwnd == hwnd).cloned()
        }
        fn monitor_work_areas(&self) -> Vec<MonitorWorkArea> {
            self.monitors.clone()
        }
        fn get_autohide_state(&self) -> Option<u32> {
            Some(self.autohide)
        }
        fn set_autohide_state(&mut self, state: u32) -> io::Result<()> {
            self.autohide = state;
            self.ops.push(format!("autohide:{state}"));
            Ok(())
        }
        fn hide_window(&mut self, hwnd: isize) -> io::Result<()> {
            if let Some(t) = self.taskbars.iter_mut().find(|t| t.hwnd == hwnd) {
                t.visible = false;
            }
            self.ops.push(format!("hide:{hwnd:#x}"));
            Ok(())
        }
        fn show_window(&mut self, hwnd: isize) -> io::Result<()> {
            if let Some(t) = self.taskbars.iter_mut().find(|t| t.hwnd == hwnd) {
                t.visible = true;
            }
            self.ops.push(format!("show:{hwnd:#x}"));
            Ok(())
        }
        fn set_work_area(&mut self, rect: Rect) -> io::Result<()> {
            if let Some(m) = self.monitors.first_mut() {
                m.work = rect;
            }
            self.ops.push(format!("work:{}", rect.bottom));
            Ok(())
        }
        fn get_minimized_arrange(&self) -> Option<i32> {
            Some(self.minimized)
        }
        fn set_minimized_arrange(&mut self, arrange: i32) -> io::Result<()> {
            self.minimized = arrange;
            self.ops.push(format!("min:{arrange}"));
            Ok(())
        }
        fn load_state(&self) -> io::Result<ShellStateFile> {
            Ok(self.state.clone())
        }
        fn save_state(&mut self, state: &ShellStateFile) -> io::Result<()> {
            self.state = state.clone();
            self.ops.push(format!("save:{}", state.pending_restore));
            Ok(())
        }
    }

    #[test]
    fn refuses_hiding_without_running_guard() {
        let mut world = FakeWorld::new(false);
        let err = TaskbarController::hide_and_claim(&mut world, 123, 456, 44).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(world.ops.is_empty());
        assert!(world.taskbars[0].visible);
    }

    #[test]
    fn saves_state_before_hiding_and_restores_cleanly() {
        let mut world = FakeWorld::new(true);
        let hidden = TaskbarController::hide_and_claim(&mut world, 777, 888, 44).unwrap();
        assert_eq!(hidden.hidden_count, 2);
        assert_eq!(hidden.skipped_count, 1);
        assert_eq!(hidden.work_areas_updated, 1);
        assert_eq!(world.ops.first().map(String::as_str), Some("save:true"));
        assert!(!world.taskbars[0].visible);
        assert!(!world.taskbars[1].visible);
        assert!(world.taskbars[2].visible); // spoofed exe untouched
        assert_eq!(world.autohide, ABS_AUTOHIDE);
        assert_eq!(world.monitors[0].work.bottom, 1036);

        let restored = TaskbarController::restore_all(&mut world).unwrap();
        assert_eq!(restored.restored_taskbars, 2);
        assert_eq!(restored.skipped_foreign, 0);
        assert_eq!(restored.restored_work_areas, 1);
        assert!(restored.restored_autohide);
        assert!(world.taskbars[0].visible);
        assert!(world.taskbars[1].visible);
        assert_eq!(world.autohide, 0);
        assert_eq!(world.monitors[0].work.bottom, 1040);
        assert!(!world.state.pending_restore);
    }

    #[test]
    fn restore_skips_reused_hwnd_with_mismatched_start_time() {
        let mut world = FakeWorld::new(true);
        TaskbarController::hide_and_claim(&mut world, 777, 888, 44).unwrap();
        // Simulate Explorer crashing and another process reusing HWND 0x200 with a new start time.
        world.taskbars[1].start_time_100ns += 99;
        world.taskbars[1].visible = false;

        let restored = TaskbarController::restore_all(&mut world).unwrap();
        assert_eq!(restored.restored_taskbars, 1);
        assert_eq!(restored.skipped_foreign, 1);
        assert!(world.taskbars[0].visible);
        assert!(!world.taskbars[1].visible);
    }
}
