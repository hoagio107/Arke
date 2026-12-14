//! Watchdog execution loop connecting [`crate::machine`] to [`crate::sys::GuardSys`], plus the
//! zero-side-effect `--dry-run` self-proof harness.

use serde::Serialize;

use crate::machine::{
    self, Action, EXIT_LEAVE, Event, FallbackReason, HANG_TICK_MS, Phase, READY_DEADLINE_MS, State,
};
use crate::sys::{FakeSys, GuardSys, HostWaitEvent};

/// Hard iteration bound preventing an infinite loop on malformed scripted events.
const MAX_STEPS: usize = 10_000;

/// Summary returned when [`run`] reaches [`Phase::Done`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RunSummary {
    /// Final fallback reason, or `None` when exited cleanly on session end.
    pub fallback_reason: Option<String>,
    /// Number of state-machine transitions processed.
    pub transitions: usize,
    /// Persisted crash count at completion.
    pub crash_count: usize,
}

fn reason_name(reason: FallbackReason) -> &'static str {
    match reason {
        FallbackReason::SafeMode => "safe_mode",
        FallbackReason::UserSkip => "user_skip",
        FallbackReason::Panic => "panic",
        FallbackReason::UserLeave => "user_leave",
        FallbackReason::CrashLoop => "crash_loop",
        FallbackReason::StartFailed => "start_failed",
    }
}

/// Runs the shell-mode watchdog until it reaches [`Phase::Done`].
pub fn run(sys: &mut impl GuardSys, panic_flag: bool) -> RunSummary {
    let now = sys.now_ms();
    let persisted = sys.load_state().unwrap_or_default();
    let mut state = State::from_history(&persisted.crash_timestamps_ms, now);
    let mut transitions = 0usize;

    let initial = Event::Start {
        safe_mode: sys.is_safe_mode(),
        shift_held: sys.is_shift_held(),
        panic_flag,
    };
    let mut pending_events = vec![initial];

    while transitions < MAX_STEPS {
        if let Phase::Done { reason } = state.phase {
            return RunSummary {
                fallback_reason: reason.map(|r| reason_name(r).to_owned()),
                transitions,
                crash_count: state.crashes.len(),
            };
        }

        let event = if pending_events.is_empty() {
            match state.phase {
                Phase::WaitingBackoff { until_ms } => {
                    let delay = until_ms.saturating_sub(sys.now_ms());
                    map_wait_event(sys.wait_backoff(delay))
                }
                Phase::Starting { .. } => map_wait_event(sys.wait_starting(READY_DEADLINE_MS)),
                Phase::Running { .. } => map_wait_event(sys.wait_running(HANG_TICK_MS)),
                Phase::Init | Phase::FallingBack { .. } | Phase::Done { .. } => break,
            }
        } else {
            pending_events.remove(0)
        };

        transitions += 1;
        let (next_state, actions) = machine::step(state, event, sys.now_ms());
        state = next_state;

        for action in actions {
            match action {
                Action::SaveCrashes => {
                    let mut file = sys.load_state().unwrap_or_default();
                    file.crash_timestamps_ms.clone_from(&state.crashes);
                    file.updated_ms = sys.now_ms();
                    let _ = sys.save_state(&file);
                }
                Action::WaitBackoff(delay_ms) => {
                    let ev = map_wait_event(sys.wait_backoff(delay_ms));
                    pending_events.push(ev);
                }
                Action::SpawnHost => {
                    let ok = sys.spawn_host();
                    pending_events.push(Event::HostSpawned(ok));
                }
                Action::KillHost => {
                    sys.kill_host();
                }
                Action::RestoreDesktopState => {
                    let _ = sys.restore_desktop_state();
                }
                Action::ClearShellValue => {
                    let ok = sys.clear_hkcu_shell();
                    pending_events.push(Event::FallbackStepDone { ok });
                }
                Action::StartExplorer => {
                    let ok = sys.start_explorer();
                    pending_events.push(Event::FallbackStepDone { ok });
                }
            }
        }
    }

    RunSummary {
        fallback_reason: Some("aborted".to_owned()),
        transitions,
        crash_count: state.crashes.len(),
    }
}

const fn map_wait_event(ev: HostWaitEvent) -> Event {
    match ev {
        HostWaitEvent::BackoffElapsed => Event::BackoffElapsed,
        HostWaitEvent::Ready => Event::HostReady,
        HostWaitEvent::ReadyTimeout => Event::ReadyTimeout,
        HostWaitEvent::HealthTick { responsive } => Event::HealthTick { responsive },
        HostWaitEvent::Exited(code) => Event::HostExited(code),
        HostWaitEvent::PanicHotkey => Event::PanicHotkey,
        HostWaitEvent::SessionEnding => Event::SessionEnding,
    }
}

/// Outcome of a single self-verification scenario in [`run_dry_run`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ScenarioCheck {
    /// Scenario identifier.
    pub name: &'static str,
    /// Whether every safety assertion passed.
    pub passed: bool,
    /// Observed fallback reason.
    pub fallback_reason: Option<String>,
    /// Number of times `HKCU\...\Winlogon\Shell` would have been cleared.
    pub cleared_shell: usize,
    /// Number of times Windows Explorer would have been started.
    pub started_explorer: usize,
    /// Number of times desktop/taskbar state would have been restored.
    pub restored_desktop: usize,
}

/// Full report emitted by `arke-shellguard --dry-run`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DryRunReport {
    /// Overall pass status across all scenarios.
    pub all_passed: bool,
    /// Individual scenario results.
    pub scenarios: Vec<ScenarioCheck>,
}

/// Executes 5 deterministic watchdog scenarios in memory (zero OS/registry writes) to prove the
/// recovery state machine before enabling Shell mode.
#[must_use]
pub fn run_dry_run() -> DryRunReport {
    let scenarios = vec![
        scenario_user_leave(),
        scenario_two_fast_crashes(),
        scenario_safe_mode(),
        scenario_shift_skip(),
        scenario_panic_hotkey(),
    ];
    let all_passed = scenarios.iter().all(|s| s.passed);
    DryRunReport {
        all_passed,
        scenarios,
    }
}

fn scenario_user_leave() -> ScenarioCheck {
    let mut sys = FakeSys::new(1_000_000);
    sys.wait_events.push_back((150, HostWaitEvent::Ready));
    sys.wait_events
        .push_back((5_000, HostWaitEvent::Exited(EXIT_LEAVE)));
    let summary = run(&mut sys, false);
    let passed = summary.fallback_reason.as_deref() == Some("user_leave")
        && sys.cleared_shell == 1
        && sys.started_explorer == 1
        && sys.restored_desktop == 1;
    ScenarioCheck {
        name: "user_leave",
        passed,
        fallback_reason: summary.fallback_reason,
        cleared_shell: sys.cleared_shell,
        started_explorer: sys.started_explorer,
        restored_desktop: sys.restored_desktop,
    }
}

fn scenario_two_fast_crashes() -> ScenarioCheck {
    let mut sys = FakeSys::new(2_000_000);
    sys.wait_events.push_back((400, HostWaitEvent::Exited(1)));
    sys.wait_events.push_back((500, HostWaitEvent::Exited(1)));
    let summary = run(&mut sys, false);
    let passed = summary.fallback_reason.as_deref() == Some("crash_loop")
        && sys.cleared_shell == 1
        && sys.started_explorer == 1
        && sys.restored_desktop == 1;
    ScenarioCheck {
        name: "two_fast_crashes",
        passed,
        fallback_reason: summary.fallback_reason,
        cleared_shell: sys.cleared_shell,
        started_explorer: sys.started_explorer,
        restored_desktop: sys.restored_desktop,
    }
}

fn scenario_safe_mode() -> ScenarioCheck {
    let mut sys = FakeSys::new(3_000_000);
    sys.safe_mode = true;
    let summary = run(&mut sys, false);
    let passed = summary.fallback_reason.as_deref() == Some("safe_mode")
        && sys.cleared_shell == 0
        && sys.started_explorer == 1
        && sys.restored_desktop == 1;
    ScenarioCheck {
        name: "safe_mode",
        passed,
        fallback_reason: summary.fallback_reason,
        cleared_shell: sys.cleared_shell,
        started_explorer: sys.started_explorer,
        restored_desktop: sys.restored_desktop,
    }
}

fn scenario_shift_skip() -> ScenarioCheck {
    let mut sys = FakeSys::new(4_000_000);
    sys.shift_held = true;
    let summary = run(&mut sys, false);
    let passed = summary.fallback_reason.as_deref() == Some("user_skip")
        && sys.cleared_shell == 0
        && sys.started_explorer == 1
        && sys.restored_desktop == 1;
    ScenarioCheck {
        name: "shift_skip",
        passed,
        fallback_reason: summary.fallback_reason,
        cleared_shell: sys.cleared_shell,
        started_explorer: sys.started_explorer,
        restored_desktop: sys.restored_desktop,
    }
}

fn scenario_panic_hotkey() -> ScenarioCheck {
    let mut sys = FakeSys::new(5_000_000);
    sys.wait_events.push_back((100, HostWaitEvent::Ready));
    sys.wait_events.push_back((500, HostWaitEvent::PanicHotkey));
    let summary = run(&mut sys, false);
    let passed = summary.fallback_reason.as_deref() == Some("panic")
        && sys.killed_host == 1
        && sys.cleared_shell == 1
        && sys.started_explorer == 1
        && sys.restored_desktop == 1;
    ScenarioCheck {
        name: "panic_hotkey",
        passed,
        fallback_reason: summary.fallback_reason,
        cleared_shell: sys.cleared_shell,
        started_explorer: sys.started_explorer,
        restored_desktop: sys.restored_desktop,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_dry_run_scenarios_pass() {
        let report = run_dry_run();
        assert!(report.all_passed, "dry run failed: {report:?}");
        assert_eq!(report.scenarios.len(), 5);
    }

    #[test]
    fn start_failure_immediately_falls_back_to_explorer() {
        let mut sys = FakeSys::new(6_000_000);
        sys.spawn_results.push_back(false);
        let summary = run(&mut sys, false);
        assert_eq!(summary.fallback_reason.as_deref(), Some("start_failed"));
        assert_eq!(sys.cleared_shell, 1);
        assert_eq!(sys.started_explorer, 1);
    }
}
