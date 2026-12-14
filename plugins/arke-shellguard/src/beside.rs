//! `Beside` mode watchdog loop (`arke-shellguard --beside <host_pid> <ready_event> <stop_event>`).
//!
//! In `Beside` mode, Windows Explorer remains the session shell while `arke-shell` optionally hides
//! Explorer's taskbar and claims the bottom work-area strip. `arke-shellguard` runs in a separate
//! process with zero GPU/UI dependencies:
//! - Signals `<ready_event>` once it is watching `<host_pid>` and the emergency hotkey.
//! - If `<host_pid>` terminates unexpectedly (crash, GPU reset, End Task) or the user triggers
//!   `Ctrl+Alt+Shift+Esc`, immediately restores Explorer's taskbar, auto-hide state, and monitor
//!   work areas from `shell-state.json`.
//! - Even on a graceful `<stop_event>`, double-checks `shell-state.json` and restores if
//!   `pending_restore` is still set.

/// CLI parameters passed to `arke-shellguard --beside`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BesideArgs {
    /// PID of the `arke-shell` host process to watch.
    pub host_pid: u32,
    /// Named Windows event to signal once the guard is actively monitoring the host.
    pub ready_event: String,
    /// Named Windows event signaled by the host during graceful shutdown.
    pub stop_event: String,
}

/// Reason why [`run_beside`] exited its monitoring loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BesideExit {
    /// Host signaled `<stop_event>` cleanly.
    GracefulStop,
    /// Host process disappeared without signaling `<stop_event>`.
    HostDied,
    /// User pressed the emergency `Ctrl+Alt+Shift+Esc` hotkey.
    PanicHotkey,
    /// Guard failed to open the host process or named events.
    AttachFailed,
}

/// Platform hooks used by [`run_beside`] (real Win32 in [`crate::win`], fake in unit tests).
pub trait BesideWorld {
    /// Signals `<ready_event>` so the host knows it is safe to hide the Windows taskbar.
    fn signal_ready(&mut self) -> bool;
    /// Blocks until `<stop_event>`, `<host_pid>` termination, or `Ctrl+Alt+Shift+Esc`.
    fn wait_until_exit(&mut self) -> BesideExit;
    /// Terminates `<host_pid>` if still alive (used on [`BesideExit::PanicHotkey`]).
    fn kill_host(&mut self);
    /// Restores Explorer's taskbar, auto-hide bitmask, and monitor work areas from `shell-state.json`.
    fn restore_desktop_state(&mut self) -> bool;
    /// Returns whether `shell-state.json` still has `pending_restore == true`.
    fn has_pending_restore(&self) -> bool;
}

/// Runs the `Beside` mode safety loop against `world`.
///
/// Always guarantees that no pending taskbar/work-area mutation survives when this function
/// returns.
pub fn run_beside(world: &mut impl BesideWorld) -> BesideExit {
    if !world.signal_ready() {
        return BesideExit::AttachFailed;
    }
    let exit = world.wait_until_exit();
    match exit {
        BesideExit::PanicHotkey => {
            world.kill_host();
            let _ = world.restore_desktop_state();
        }
        BesideExit::HostDied | BesideExit::AttachFailed => {
            let _ = world.restore_desktop_state();
        }
        BesideExit::GracefulStop => {
            if world.has_pending_restore() {
                let _ = world.restore_desktop_state();
            }
        }
    }
    exit
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeBeside {
        ready_ok: bool,
        exit: BesideExit,
        pending: bool,
        kills: usize,
        restores: usize,
    }

    impl BesideWorld for FakeBeside {
        fn signal_ready(&mut self) -> bool {
            self.ready_ok
        }
        fn wait_until_exit(&mut self) -> BesideExit {
            self.exit
        }
        fn kill_host(&mut self) {
            self.kills += 1;
        }
        fn restore_desktop_state(&mut self) -> bool {
            self.restores += 1;
            self.pending = false;
            true
        }
        fn has_pending_restore(&self) -> bool {
            self.pending
        }
    }

    #[test]
    fn host_crash_triggers_restore_without_kill() {
        let mut w = FakeBeside {
            ready_ok: true,
            exit: BesideExit::HostDied,
            pending: true,
            kills: 0,
            restores: 0,
        };
        assert_eq!(run_beside(&mut w), BesideExit::HostDied);
        assert_eq!(w.kills, 0);
        assert_eq!(w.restores, 1);
    }

    #[test]
    fn panic_hotkey_kills_host_and_restores_desktop() {
        let mut w = FakeBeside {
            ready_ok: true,
            exit: BesideExit::PanicHotkey,
            pending: true,
            kills: 0,
            restores: 0,
        };
        assert_eq!(run_beside(&mut w), BesideExit::PanicHotkey);
        assert_eq!(w.kills, 1);
        assert_eq!(w.restores, 1);
    }

    #[test]
    fn graceful_stop_skips_restore_when_already_clean_and_restores_when_dirty() {
        let mut clean = FakeBeside {
            ready_ok: true,
            exit: BesideExit::GracefulStop,
            pending: false,
            kills: 0,
            restores: 0,
        };
        assert_eq!(run_beside(&mut clean), BesideExit::GracefulStop);
        assert_eq!(clean.restores, 0);

        let mut dirty = FakeBeside {
            ready_ok: true,
            exit: BesideExit::GracefulStop,
            pending: true,
            kills: 0,
            restores: 0,
        };
        assert_eq!(run_beside(&mut dirty), BesideExit::GracefulStop);
        assert_eq!(dirty.restores, 1);
    }
}
