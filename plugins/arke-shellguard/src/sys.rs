//! OS abstraction trait ([`GuardSys`]) and deterministic fake OS ([`FakeSys`]) for the watchdog
//! runner and `--dry-run` self-proof.

use std::collections::VecDeque;
use std::io;

use crate::machine::Millis;
use crate::statefile::ShellStateFile;

/// Event observed while waiting on the host or a backoff timer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostWaitEvent {
    /// Backoff sleep elapsed normally.
    BackoffElapsed,
    /// Host signaled its readiness event.
    Ready,
    /// Host timed out before signaling readiness.
    ReadyTimeout,
    /// Periodic host responsiveness tick.
    HealthTick {
        /// Whether the host responded within the probe window.
        responsive: bool,
    },
    /// Host process exited with `code`.
    Exited(i32),
    /// User pressed `Ctrl+Alt+Shift+Esc`.
    PanicHotkey,
    /// Windows session is ending cleanly.
    SessionEnding,
}

/// Platform interface consumed by [`crate::runner::run`].
pub trait GuardSys {
    /// Returns Unix epoch milliseconds.
    fn now_ms(&self) -> Millis;
    /// Whether Windows booted in Safe Mode (`SM_CLEANBOOT != 0`).
    fn is_safe_mode(&self) -> bool;
    /// Whether either Shift key is currently depressed.
    fn is_shift_held(&self) -> bool;
    /// Loads `shell-state.json`.
    fn load_state(&self) -> io::Result<ShellStateFile>;
    /// Atomically saves `shell-state.json`.
    fn save_state(&mut self, state: &ShellStateFile) -> io::Result<()>;
    /// Launches `arke-shell.exe --shell`, returning `true` if spawned.
    fn spawn_host(&mut self) -> bool;
    /// Terminates the active `arke-shell.exe` process if still running.
    fn kill_host(&mut self);
    /// Waits up to `delay_ms` for backoff completion, panic hotkey, or session end.
    fn wait_backoff(&mut self, delay_ms: Millis) -> HostWaitEvent;
    /// Waits up to `deadline_ms` for host readiness, exit, panic hotkey, or session end.
    fn wait_starting(&mut self, deadline_ms: Millis) -> HostWaitEvent;
    /// Waits up to `tick_ms` for host exit, health tick, panic hotkey, or session end.
    fn wait_running(&mut self, tick_ms: Millis) -> HostWaitEvent;
    /// Restores any recorded taskbars, work areas, auto-hide, and minimized metrics.
    fn restore_desktop_state(&mut self) -> bool;
    /// Deletes `HKCU\Software\Microsoft\Windows NT\CurrentVersion\Winlogon\Shell`.
    fn clear_hkcu_shell(&mut self) -> bool;
    /// Launches `%SystemRoot%\explorer.exe` and waits up to 10 s for the shell window.
    fn start_explorer(&mut self) -> bool;
}

/// Deterministic in-memory [`GuardSys`] used by unit tests and `arke-shellguard --dry-run`.
#[derive(Clone, Debug)]
pub struct FakeSys {
    /// Simulated wall clock in Unix milliseconds.
    pub now: Millis,
    /// Simulated `SM_CLEANBOOT != 0`.
    pub safe_mode: bool,
    /// Simulated Shift key held at sign-in.
    pub shift_held: bool,
    /// Simulated persisted `shell-state.json`.
    pub state: ShellStateFile,
    /// Queue of results returned by successive [`GuardSys::spawn_host`] calls.
    pub spawn_results: VecDeque<bool>,
    /// Queue of scripted wait events with the time delta (`ms`) to advance [`Self::now`].
    pub wait_events: VecDeque<(Millis, HostWaitEvent)>,
    /// Recorded trace of side effects performed by [`crate::runner::run`].
    pub log: Vec<String>,
    /// Number of times `clear_hkcu_shell` was invoked.
    pub cleared_shell: usize,
    /// Number of times `start_explorer` was invoked.
    pub started_explorer: usize,
    /// Number of times `restore_desktop_state` was invoked.
    pub restored_desktop: usize,
    /// Number of times `kill_host` was invoked.
    pub killed_host: usize,
}

impl FakeSys {
    /// Constructs a new [`FakeSys`] starting at `now_ms`.
    #[must_use]
    pub fn new(now_ms: Millis) -> Self {
        Self {
            now: now_ms,
            safe_mode: false,
            shift_held: false,
            state: ShellStateFile::default(),
            spawn_results: VecDeque::new(),
            wait_events: VecDeque::new(),
            log: Vec::new(),
            cleared_shell: 0,
            started_explorer: 0,
            restored_desktop: 0,
            killed_host: 0,
        }
    }

    fn pop_wait(&mut self, fallback: HostWaitEvent) -> HostWaitEvent {
        if let Some((dt, ev)) = self.wait_events.pop_front() {
            self.now = self.now.saturating_add(dt);
            ev
        } else {
            fallback
        }
    }
}

impl GuardSys for FakeSys {
    fn now_ms(&self) -> Millis {
        self.now
    }

    fn is_safe_mode(&self) -> bool {
        self.safe_mode
    }

    fn is_shift_held(&self) -> bool {
        self.shift_held
    }

    fn load_state(&self) -> io::Result<ShellStateFile> {
        Ok(self.state.clone())
    }

    fn save_state(&mut self, state: &ShellStateFile) -> io::Result<()> {
        self.state = state.clone();
        self.log
            .push(format!("save_crashes:{}", state.crash_timestamps_ms.len()));
        Ok(())
    }

    fn spawn_host(&mut self) -> bool {
        let ok = self.spawn_results.pop_front().unwrap_or(true);
        self.log.push(format!("spawn_host:{ok}"));
        ok
    }

    fn kill_host(&mut self) {
        self.killed_host += 1;
        self.log.push("kill_host".to_owned());
    }

    fn wait_backoff(&mut self, delay_ms: Millis) -> HostWaitEvent {
        self.log.push(format!("wait_backoff:{delay_ms}"));
        self.pop_wait(HostWaitEvent::BackoffElapsed)
    }

    fn wait_starting(&mut self, _deadline_ms: Millis) -> HostWaitEvent {
        self.pop_wait(HostWaitEvent::ReadyTimeout)
    }

    fn wait_running(&mut self, _tick_ms: Millis) -> HostWaitEvent {
        self.pop_wait(HostWaitEvent::SessionEnding)
    }

    fn restore_desktop_state(&mut self) -> bool {
        self.restored_desktop += 1;
        self.log.push("restore_desktop_state".to_owned());
        true
    }

    fn clear_hkcu_shell(&mut self) -> bool {
        self.cleared_shell += 1;
        self.log.push("clear_hkcu_shell".to_owned());
        true
    }

    fn start_explorer(&mut self) -> bool {
        self.started_explorer += 1;
        self.log.push("start_explorer".to_owned());
        true
    }
}
