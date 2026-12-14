//! Pure shell-watchdog state machine: crash-loop detection, exponential backoff, Safe Mode /
//! Shift-skip bypass, hung-host termination, and deterministic fallback to Windows Explorer.
//!
//! Zero OS calls, zero clocks: callers supply `now_ms` (Unix epoch milliseconds) and execute the
//! returned [`Action`] list via [`crate::sys::GuardSys`].

/// Wall-clock milliseconds since the Unix epoch.
pub type Millis = u64;

/// Three crashes inside 60 seconds trigger immediate fallback to Windows Explorer.
pub const CRASH_WINDOW_MS: Millis = 60_000;
/// Maximum crashes allowed inside [`CRASH_WINDOW_MS`] before fallback.
pub const CRASH_LIMIT: usize = 3;
/// Exiting within 3 seconds of launch counts as a "fast crash".
pub const FAST_CRASH_MS: Millis = 3_000;
/// Two consecutive fast crashes trigger immediate fallback to Windows Explorer.
pub const FAST_CRASH_LIMIT: usize = 2;
/// Six crashes inside 10 minutes trigger fallback even if each session ran for a while.
pub const LONG_WINDOW_MS: Millis = 600_000;
/// Maximum crashes allowed inside [`LONG_WINDOW_MS`] before fallback.
pub const LONG_LIMIT: usize = 6;
/// Deadline for a newly launched shell host to signal readiness.
pub const READY_DEADLINE_MS: Millis = 30_000;
/// Interval between responsiveness checks on the running shell host.
pub const HANG_TICK_MS: Millis = 10_000;
/// Consecutive unresponsive ticks before the hung host is terminated.
pub const HANG_TICKS: u32 = 2;
/// Backoff delays before the 1st, 2nd, and subsequent restarts within [`LONG_WINDOW_MS`].
pub const BACKOFF_MS: [Millis; 3] = [0, 1_000, 3_000];
/// Maximum time waited for `explorer.exe`'s desktop to appear during fallback.
pub const EXPLORER_WAIT_MS: Millis = 10_000;
/// Crashes stamped further in the future than 24 h (clock jump) are discarded on load.
pub const FUTURE_TOLERANCE_MS: Millis = 86_400_000;
/// Maximum persisted crash timestamps retained in state.
const MAX_CRASHES: usize = 32;

/// Host exit code meaning "the user explicitly chose to return to Windows Explorer".
pub const EXIT_LEAVE: i32 = 78;
/// Host exit code meaning "restart cleanly (update/settings applied)" without counting as a crash.
pub const EXIT_RESTART: i32 = 77;
/// Standard exit code `0` without an explicit leave request: restarted, but counted as a fast crash
/// if it died immediately after launch so a broken host cannot spin forever.
pub const EXIT_CLEAN: i32 = 0;

/// Why the watchdog fell back to Windows Explorer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackReason {
    /// Windows booted in Safe Mode (`SM_CLEANBOOT != 0`): keep `Winlogon\Shell` untouched.
    SafeMode,
    /// User held `Shift` at sign-in: launch Explorer once without clearing `Winlogon\Shell`.
    UserSkip,
    /// Emergency hotkey (`Ctrl+Alt+Shift+Esc`) or `--panic` CLI invocation.
    Panic,
    /// User requested leaving Arke Shell (`EXIT_LEAVE`).
    UserLeave,
    /// Host crashed repeatedly inside the short, fast, or 10-minute crash window.
    CrashLoop,
    /// Host binary could not be located or spawned.
    StartFailed,
}

impl FallbackReason {
    /// Whether this fallback should also clear per-user `HKCU\...\Winlogon\Shell` so the next
    /// sign-in lands directly in Windows Explorer.
    #[must_use]
    pub const fn clears_shell_value(self) -> bool {
        matches!(
            self,
            Self::Panic | Self::UserLeave | Self::CrashLoop | Self::StartFailed
        )
    }
}

/// Guard lifecycle phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Initial state before startup probes run.
    Init,
    /// Waiting for backoff timer before launching `arke-shell`.
    WaitingBackoff {
        /// Wall-clock deadline when launch should occur.
        until_ms: Millis,
    },
    /// `arke-shell` spawned; waiting for it to signal readiness before [`READY_DEADLINE_MS`].
    Starting {
        /// Timestamp when the host process was launched.
        started_ms: Millis,
    },
    /// `arke-shell` signaled ready and is running normally.
    Running {
        /// Timestamp when the host process was launched.
        started_ms: Millis,
        /// Consecutive hung-window health ticks observed.
        hung_ticks: u32,
    },
    /// Restoring Windows Explorer (optionally clearing `Winlogon\Shell` first).
    FallingBack {
        /// Why fallback began.
        reason: FallbackReason,
        /// Whether `Winlogon\Shell` has already been handled.
        shell_cleared: bool,
    },
    /// Terminal state: guard may exit cleanly.
    Done {
        /// Optional fallback reason if exited via fallback.
        reason: Option<FallbackReason>,
    },
}

/// Pure watchdog state passed into [`step`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    /// Current lifecycle phase.
    pub phase: Phase,
    /// Recent crash timestamps (ascending, pruned to [`LONG_WINDOW_MS`]).
    pub crashes: Vec<Millis>,
    /// Number of consecutive fast crashes (`< FAST_CRASH_MS`).
    pub fast_streak: usize,
}

impl State {
    /// Creates an initial state from persisted crash timestamps, normalizing clock jumps.
    #[must_use]
    pub fn from_history(history: &[Millis], now_ms: Millis) -> Self {
        let mut crashes: Vec<Millis> = history
            .iter()
            .copied()
            .filter(|&ts| {
                ts <= now_ms.saturating_add(FUTURE_TOLERANCE_MS)
                    && now_ms.saturating_sub(ts) <= LONG_WINDOW_MS
            })
            .collect();
        crashes.sort_unstable();
        if crashes.len() > MAX_CRASHES {
            let drop_n = crashes.len() - MAX_CRASHES;
            crashes.drain(..drop_n);
        }
        Self {
            phase: Phase::Init,
            crashes,
            fast_streak: 0,
        }
    }

    fn record_crash(&mut self, now_ms: Millis, fast: bool) -> bool {
        self.crashes
            .retain(|&ts| now_ms.saturating_sub(ts) <= LONG_WINDOW_MS);
        self.crashes.push(now_ms);
        if self.crashes.len() > MAX_CRASHES {
            let drop_n = self.crashes.len() - MAX_CRASHES;
            self.crashes.drain(..drop_n);
        }
        if fast {
            self.fast_streak = self.fast_streak.saturating_add(1);
        } else {
            self.fast_streak = 0;
        }
        let recent_60s = self
            .crashes
            .iter()
            .filter(|&&ts| now_ms.saturating_sub(ts) <= CRASH_WINDOW_MS)
            .count();
        recent_60s >= CRASH_LIMIT
            || self.fast_streak >= FAST_CRASH_LIMIT
            || self.crashes.len() >= LONG_LIMIT
    }

    fn next_backoff_ms(&self, now_ms: Millis) -> Millis {
        let count = self
            .crashes
            .iter()
            .filter(|&&ts| now_ms.saturating_sub(ts) <= LONG_WINDOW_MS)
            .count();
        let idx = count.saturating_sub(1).min(BACKOFF_MS.len() - 1);
        BACKOFF_MS[idx]
    }
}

/// Inputs fed into [`step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// Initial startup observation from the OS.
    Start {
        /// Windows booted into Safe Mode.
        safe_mode: bool,
        /// User held Shift during sign-in.
        shift_held: bool,
        /// User explicitly invoked `--panic`.
        panic_flag: bool,
    },
    /// Backoff sleep elapsed.
    BackoffElapsed,
    /// Host spawn completed (`true` if started, `false` if failed).
    HostSpawned(bool),
    /// Host signaled its readiness event.
    HostReady,
    /// Host did not signal readiness before [`READY_DEADLINE_MS`].
    ReadyTimeout,
    /// Periodic responsiveness probe result (`true` = responsive, `false` = hung).
    HealthTick {
        /// Whether the host responded within the probe window.
        responsive: bool,
    },
    /// Host process terminated with `exit_code`.
    HostExited(i32),
    /// Emergency panic hotkey (`Ctrl+Alt+Shift+Esc`) pressed.
    PanicHotkey,
    /// Windows session is logging off / shutting down cleanly.
    SessionEnding,
    /// Completion of a single fallback step (`ClearShellValue` or `StartExplorer`).
    FallbackStepDone {
        /// Whether the OS call succeeded.
        ok: bool,
    },
}

/// Commands emitted by [`step`] for [`crate::runner`] to execute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Persist updated crash timestamps to `shell-state.json`.
    SaveCrashes,
    /// Sleep for `delay_ms` (interruptible by emergency hotkey or session end).
    WaitBackoff(Millis),
    /// Launch `arke-shell.exe --shell`.
    SpawnHost,
    /// Forcefully terminate a hung or timed-out `arke-shell.exe`.
    KillHost,
    /// Restore any hidden taskbars / work areas / minimized metrics recorded in `shell-state.json`.
    RestoreDesktopState,
    /// Remove `HKCU\Software\Microsoft\Windows NT\CurrentVersion\Winlogon\Shell`.
    ClearShellValue,
    /// Launch `%SystemRoot%\explorer.exe` and wait up to [`EXPLORER_WAIT_MS`] for desktop shell.
    StartExplorer,
}

/// Pure transition function: advances `state` on `event` at `now_ms`, returning ordered [`Action`]s.
#[must_use]
pub fn step(mut state: State, event: Event, now_ms: Millis) -> (State, Vec<Action>) {
    let mut actions = Vec::new();
    match (state.phase, event) {
        (
            Phase::Init,
            Event::Start {
                safe_mode,
                shift_held,
                panic_flag,
            },
        ) => handle_start(
            &mut state,
            safe_mode,
            shift_held,
            panic_flag,
            now_ms,
            &mut actions,
        ),
        (Phase::WaitingBackoff { .. }, Event::BackoffElapsed) => {
            state.phase = Phase::Starting { started_ms: now_ms };
            actions.push(Action::SpawnHost);
        }
        (Phase::Starting { .. }, Event::HostSpawned(false)) => {
            begin_fallback(&mut state, FallbackReason::StartFailed, &mut actions);
        }
        (Phase::Starting { started_ms }, Event::HostReady) => {
            state.phase = Phase::Running {
                started_ms,
                hung_ticks: 0,
            };
        }
        (Phase::Starting { .. }, Event::ReadyTimeout) => {
            actions.push(Action::KillHost);
            handle_crash(&mut state, now_ms, true, &mut actions);
        }
        (
            Phase::Running {
                started_ms,
                hung_ticks,
            },
            Event::HealthTick { responsive },
        ) => handle_health_tick(
            &mut state,
            started_ms,
            hung_ticks,
            responsive,
            now_ms,
            &mut actions,
        ),
        (
            Phase::Starting { started_ms } | Phase::Running { started_ms, .. },
            Event::HostExited(code),
        ) => handle_host_exit(&mut state, started_ms, code, now_ms, &mut actions),
        (
            Phase::Starting { .. } | Phase::Running { .. } | Phase::WaitingBackoff { .. },
            Event::PanicHotkey,
        ) => {
            if matches!(state.phase, Phase::Starting { .. } | Phase::Running { .. }) {
                actions.push(Action::KillHost);
            }
            begin_fallback(&mut state, FallbackReason::Panic, &mut actions);
        }
        (
            Phase::Starting { .. } | Phase::Running { .. } | Phase::WaitingBackoff { .. },
            Event::SessionEnding,
        ) => {
            actions.push(Action::RestoreDesktopState);
            state.phase = Phase::Done { reason: None };
        }
        (
            Phase::FallingBack {
                reason,
                shell_cleared: false,
            },
            Event::FallbackStepDone { .. },
        ) => {
            // Even if clearing the registry failed, always proceed to launch Explorer so the user
            // gets a usable desktop immediately.
            state.phase = Phase::FallingBack {
                reason,
                shell_cleared: true,
            };
            actions.push(Action::StartExplorer);
        }
        (
            Phase::FallingBack {
                reason,
                shell_cleared: true,
            },
            Event::FallbackStepDone { .. },
        ) => {
            state.phase = Phase::Done {
                reason: Some(reason),
            };
        }
        _ => {}
    }
    (state, actions)
}

fn handle_start(
    state: &mut State,
    safe_mode: bool,
    shift_held: bool,
    panic_flag: bool,
    now_ms: Millis,
    actions: &mut Vec<Action>,
) {
    if panic_flag {
        begin_fallback(state, FallbackReason::Panic, actions);
    } else if safe_mode {
        begin_fallback(state, FallbackReason::SafeMode, actions);
    } else if shift_held {
        begin_fallback(state, FallbackReason::UserSkip, actions);
    } else {
        state.phase = Phase::Starting { started_ms: now_ms };
        actions.push(Action::SpawnHost);
    }
}

fn handle_health_tick(
    state: &mut State,
    started_ms: Millis,
    hung_ticks: u32,
    responsive: bool,
    now_ms: Millis,
    actions: &mut Vec<Action>,
) {
    if responsive {
        state.phase = Phase::Running {
            started_ms,
            hung_ticks: 0,
        };
        return;
    }
    let next_ticks = hung_ticks.saturating_add(1);
    if next_ticks >= HANG_TICKS {
        actions.push(Action::KillHost);
        let fast = now_ms.saturating_sub(started_ms) < FAST_CRASH_MS;
        handle_crash(state, now_ms, fast, actions);
    } else {
        state.phase = Phase::Running {
            started_ms,
            hung_ticks: next_ticks,
        };
    }
}

fn handle_host_exit(
    state: &mut State,
    started_ms: Millis,
    code: i32,
    now_ms: Millis,
    actions: &mut Vec<Action>,
) {
    if code == EXIT_LEAVE {
        begin_fallback(state, FallbackReason::UserLeave, actions);
    } else if code == EXIT_RESTART {
        state.fast_streak = 0;
        state.phase = Phase::Starting { started_ms: now_ms };
        actions.push(Action::SpawnHost);
    } else {
        let fast = now_ms.saturating_sub(started_ms) < FAST_CRASH_MS;
        handle_crash(state, now_ms, fast, actions);
    }
}

fn handle_crash(state: &mut State, now_ms: Millis, fast: bool, actions: &mut Vec<Action>) {
    let looped = state.record_crash(now_ms, fast);
    actions.push(Action::SaveCrashes);
    if looped {
        begin_fallback(state, FallbackReason::CrashLoop, actions);
    } else {
        let delay = state.next_backoff_ms(now_ms);
        if delay == 0 {
            state.phase = Phase::Starting { started_ms: now_ms };
            actions.push(Action::SpawnHost);
        } else {
            state.phase = Phase::WaitingBackoff {
                until_ms: now_ms.saturating_add(delay),
            };
            actions.push(Action::WaitBackoff(delay));
        }
    }
}

fn begin_fallback(state: &mut State, reason: FallbackReason, actions: &mut Vec<Action>) {
    actions.push(Action::RestoreDesktopState);
    if reason.clears_shell_value() {
        state.phase = Phase::FallingBack {
            reason,
            shell_cleared: false,
        };
        actions.push(Action::ClearShellValue);
    } else {
        state.phase = Phase::FallingBack {
            reason,
            shell_cleared: true,
        };
        actions.push(Action::StartExplorer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_mode_and_shift_skip_start_explorer_without_clearing_registry() {
        for (safe_mode, shift_held, expected) in [
            (true, false, FallbackReason::SafeMode),
            (false, true, FallbackReason::UserSkip),
        ] {
            let s = State::from_history(&[], 1_000_000);
            let (s, acts) = step(
                s,
                Event::Start {
                    safe_mode,
                    shift_held,
                    panic_flag: false,
                },
                1_000_000,
            );
            assert_eq!(
                acts,
                vec![Action::RestoreDesktopState, Action::StartExplorer]
            );
            assert_eq!(
                s.phase,
                Phase::FallingBack {
                    reason: expected,
                    shell_cleared: true
                }
            );
        }
    }

    #[test]
    fn panic_clears_shell_value_before_starting_explorer() {
        let s = State::from_history(&[], 1_000_000);
        let (s, acts) = step(
            s,
            Event::Start {
                safe_mode: false,
                shift_held: false,
                panic_flag: true,
            },
            1_000_000,
        );
        assert_eq!(
            acts,
            vec![Action::RestoreDesktopState, Action::ClearShellValue]
        );
        let (s, acts) = step(s, Event::FallbackStepDone { ok: true }, 1_000_010);
        assert_eq!(acts, vec![Action::StartExplorer]);
        let (s, acts) = step(s, Event::FallbackStepDone { ok: true }, 1_000_020);
        assert!(acts.is_empty());
        assert_eq!(
            s.phase,
            Phase::Done {
                reason: Some(FallbackReason::Panic)
            }
        );
    }

    #[test]
    fn two_fast_crashes_trigger_crash_loop_fallback() {
        let mut t = 1_000_000;
        let s = State::from_history(&[], t);
        let (s, acts) = step(
            s,
            Event::Start {
                safe_mode: false,
                shift_held: false,
                panic_flag: false,
            },
            t,
        );
        assert_eq!(acts, vec![Action::SpawnHost]);

        // 1st fast crash (after 500ms) -> immediate restart (backoff 0)
        t += 500;
        let (s, acts) = step(s, Event::HostExited(1), t);
        assert_eq!(acts, vec![Action::SaveCrashes, Action::SpawnHost]);

        // 2nd fast crash (after 800ms) -> CrashLoop -> Restore + ClearShellValue
        t += 800;
        let (s, acts) = step(s, Event::HostExited(EXIT_CLEAN), t);
        assert_eq!(
            acts,
            vec![
                Action::SaveCrashes,
                Action::RestoreDesktopState,
                Action::ClearShellValue,
            ]
        );
        assert_eq!(
            s.phase,
            Phase::FallingBack {
                reason: FallbackReason::CrashLoop,
                shell_cleared: false
            }
        );
    }

    #[test]
    fn three_slow_crashes_within_60s_trigger_fallback_and_restart_code_does_not() {
        let mut t = 2_000_000;
        let s = State::from_history(&[], t);
        let (s, _) = step(
            s,
            Event::Start {
                safe_mode: false,
                shift_held: false,
                panic_flag: false,
            },
            t,
        );
        // Clean restart (code 77) never counts as crash.
        t += 100;
        let (s, acts) = step(s, Event::HostExited(EXIT_RESTART), t);
        assert_eq!(acts, vec![Action::SpawnHost]);
        assert!(s.crashes.is_empty());

        // Crash 1 after 10s -> immediate restart
        t += 10_000;
        let (s, acts) = step(s, Event::HostExited(1), t);
        assert_eq!(acts, vec![Action::SaveCrashes, Action::SpawnHost]);

        // Crash 2 after 10s -> 1s backoff
        t += 10_000;
        let (s, acts) = step(s, Event::HostExited(1), t);
        assert_eq!(acts, vec![Action::SaveCrashes, Action::WaitBackoff(1_000)]);
        t += 1_000;
        let (s, acts) = step(s, Event::BackoffElapsed, t);
        assert_eq!(acts, vec![Action::SpawnHost]);

        // Crash 3 after 10s (still within 60s of crash 1) -> CrashLoop fallback
        t += 10_000;
        let (s, acts) = step(s, Event::HostExited(1), t);
        assert_eq!(
            acts,
            vec![
                Action::SaveCrashes,
                Action::RestoreDesktopState,
                Action::ClearShellValue,
            ]
        );
        assert_eq!(
            s.phase,
            Phase::FallingBack {
                reason: FallbackReason::CrashLoop,
                shell_cleared: false
            }
        );
    }

    #[test]
    fn hung_host_is_killed_after_two_consecutive_ticks() {
        let mut t = 5_000_000;
        let s = State::from_history(&[], t);
        let (s, _) = step(
            s,
            Event::Start {
                safe_mode: false,
                shift_held: false,
                panic_flag: false,
            },
            t,
        );
        let (s, _) = step(s, Event::HostReady, t + 200);
        t += 10_000;
        let (s, acts) = step(s, Event::HealthTick { responsive: false }, t);
        assert!(acts.is_empty());
        t += 10_000;
        let (s, acts) = step(s, Event::HealthTick { responsive: false }, t);
        assert_eq!(
            acts,
            vec![Action::KillHost, Action::SaveCrashes, Action::SpawnHost]
        );
        assert_eq!(s.crashes.len(), 1);
    }

    #[test]
    fn history_discards_stale_and_future_clock_jump_entries() {
        let now = 10_000_000;
        let history = [
            now - LONG_WINDOW_MS - 1,
            now - 5_000,
            now + FUTURE_TOLERANCE_MS + 10,
        ];
        let s = State::from_history(&history, now);
        assert_eq!(s.crashes, vec![now - 5_000]);
    }
}
