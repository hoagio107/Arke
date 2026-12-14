//! Host lifecycle: session-scoped single instance, `ShellMode` (`Beside` vs `Shell`),
//! `arke-shellguard --beside` handshake & watchdog backoff, and safe Explorer taskbar hide/restore.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::time::Duration;

#[cfg(windows)]
use arke_shellguard::paths::{self, GUARD_EXE_NAME};
#[cfg(not(windows))]
use arke_shellguard::tbctl::{HideOutcome, RestoreOutcome};
#[cfg(windows)]
use arke_shellguard::tbctl::{HideOutcome, RestoreOutcome, TaskbarController};

/// Operating mode for `arke-shell`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShellMode {
    /// Running alongside Windows Explorer (`GetShellWindow() != 0`).
    Beside,
    /// Running as the session shell under `arke-shellguard --shell` (`GetShellWindow() == 0`).
    Shell,
}

/// Startup options parsed from the `arke-shell` command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HostOptions {
    /// Requested shell mode (auto-detected unless `--shell` was passed).
    pub(crate) mode: ShellMode,
    /// Named Windows event to signal once the UI host is up (passed by `arke-shellguard --shell`).
    pub(crate) ready_event: Option<String>,
}

/// Session-scoped single-instance lock so two `arke-shell` hosts never collide in one session.
pub(crate) struct SingleInstanceLock {
    #[cfg(windows)]
    _mutex: windows::core::Owned<windows::Win32::Foundation::HANDLE>,
}

impl SingleInstanceLock {
    /// Attempts to claim the per-session `Local\ArkeShell-s<sid>` mutex.
    ///
    /// Returns `Ok(None)` when another `arke-shell` instance is already running in this session.
    pub(crate) fn try_acquire() -> io::Result<Option<Self>> {
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
            use windows::Win32::System::Threading::CreateMutexW;
            use windows::core::{Owned, PCWSTR};

            let name = format!("Local\\ArkeShell-s{}", current_session_id());
            let wide = arke_core::wide(&name);
            // SAFETY: `wide` is NUL-terminated UTF-16 for the duration of `CreateMutexW`.
            let raw = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }
                .map_err(io::Error::other)?;
            // SAFETY: `raw` is a fresh handle owned solely by this wrapper.
            let owned = unsafe { Owned::new(raw) };
            // SAFETY: thread-local Win32 last-error read.
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                return Ok(None);
            }
            Ok(Some(Self { _mutex: owned }))
        }
        #[cfg(not(windows))]
        {
            Ok(Some(Self {}))
        }
    }
}

#[cfg(windows)]
fn current_session_id() -> u32 {
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let mut sid = 0u32;
    // SAFETY: `sid` is a valid writable `u32` out-pointer.
    let _ = unsafe { ProcessIdToSessionId(std::process::id(), &raw mut sid) };
    sid
}

/// Thread-safe RAII wrapper for a Win32 kernel synchronization `HANDLE` (such as an Event).
#[cfg(windows)]
struct SendEventHandle(isize);

#[cfg(windows)]
impl SendEventHandle {
    fn from_raw(h: windows::Win32::Foundation::HANDLE) -> Self {
        Self(h.0 as isize)
    }

    fn as_handle(&self) -> windows::Win32::Foundation::HANDLE {
        windows::Win32::Foundation::HANDLE(self.0 as *mut core::ffi::c_void)
    }
}

#[cfg(windows)]
impl Drop for SendEventHandle {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: `self.0` was created by `CreateEventW` and owned exclusively by this wrapper.
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.as_handle()) };
        }
    }
}

/// Signals `<ready_event>` when `arke-shell` was started by `arke-shellguard --shell`.
pub(crate) fn signal_shell_ready_event(name: &str) {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
        use windows::core::{Owned, PCWSTR};

        let wide = arke_core::wide(name);
        // SAFETY: `wide` is NUL-terminated UTF-16 for the duration of `OpenEventW`.
        if let Ok(raw) = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wide.as_ptr())) } {
            // SAFETY: `raw` is a newly opened handle owned solely by this scope.
            let handle = unsafe { Owned::new(raw) };
            // SAFETY: `handle` was opened with `EVENT_MODIFY_STATE`.
            let _ = unsafe { SetEvent(*handle) };
        }
    }
    #[cfg(not(windows))]
    {
        let _ = name;
    }
}

/// Live bridge to `arke-shellguard --beside` ensuring Explorer's taskbar is NEVER hidden without
/// an active, out-of-process watchdog ready to restore it on crash.
pub(crate) struct GuardBridge {
    mode: ShellMode,
    guard_alive: Arc<AtomicBool>,
    shutting_down: Arc<AtomicBool>,
    #[cfg(windows)]
    stop_event_name: String,
    #[cfg(windows)]
    stop_event: Option<SendEventHandle>,
}

impl GuardBridge {
    /// Starts `arke-shellguard --beside` (in `Beside` mode) and waits up to 4 seconds for its
    /// ready signal. In `Shell` mode the parent process *is* `arke-shellguard --shell`.
    #[must_use]
    pub(crate) fn start(mode: ShellMode) -> Self {
        let guard_alive = Arc::new(AtomicBool::new(mode == ShellMode::Shell));
        let shutting_down = Arc::new(AtomicBool::new(false));
        #[cfg(windows)]
        {
            if mode == ShellMode::Shell {
                return Self {
                    mode,
                    guard_alive,
                    shutting_down,
                    stop_event_name: String::new(),
                    stop_event: None,
                };
            }
            Self::start_beside(guard_alive, shutting_down)
        }
        #[cfg(not(windows))]
        {
            Self {
                mode,
                guard_alive,
                shutting_down,
            }
        }
    }

    #[cfg(windows)]
    fn start_beside(guard_alive: Arc<AtomicBool>, shutting_down: Arc<AtomicBool>) -> Self {
        use std::os::windows::process::CommandExt as _;
        use std::process::{Command, Stdio};

        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
        use windows::core::PCWSTR;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let pid = std::process::id();
        let ready_name = format!("Local\\ArkeShellBesideReady-{pid}");
        let stop_name = format!("Local\\ArkeShellBesideStop-{pid}");

        let wide_ready = arke_core::wide(&ready_name);
        let wide_stop = arke_core::wide(&stop_name);
        // SAFETY: `wide_ready` is NUL-terminated UTF-16; creates manual-reset unsignaled event.
        let ready_raw = unsafe { CreateEventW(None, true, false, PCWSTR(wide_ready.as_ptr())) };
        // SAFETY: `wide_stop` is NUL-terminated UTF-16; creates manual-reset unsignaled event.
        let stop_raw = unsafe { CreateEventW(None, true, false, PCWSTR(wide_stop.as_ptr())) };

        let (Ok(ready_raw), Ok(stop_raw)) = (ready_raw, stop_raw) else {
            return Self {
                mode: ShellMode::Beside,
                guard_alive,
                shutting_down,
                stop_event_name: stop_name,
                stop_event: None,
            };
        };
        let ready_ev = SendEventHandle::from_raw(ready_raw);
        let stop_ev = SendEventHandle::from_raw(stop_raw);

        let Some(guard_exe) = paths::sibling_exe(GUARD_EXE_NAME) else {
            return Self {
                mode: ShellMode::Beside,
                guard_alive,
                shutting_down,
                stop_event_name: stop_name,
                stop_event: Some(stop_ev),
            };
        };

        let spawned = Command::new(&guard_exe)
            .args(["--beside", &pid.to_string(), &ready_name, &stop_name])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();

        if let Ok(mut child) = spawned {
            // Wait up to 4 s for `arke-shellguard` to confirm it is watching us.
            // SAFETY: `ready_ev` is a live synchronization event handle.
            let signaled =
                unsafe { WaitForSingleObject(ready_ev.as_handle(), 4_000) } == WAIT_OBJECT_0;
            guard_alive.store(signaled, Ordering::Release);

            // Background supervisor: keeps `guard_alive` accurate and restarts guard with
            // backoff (5 s / 15 s / 60 s) if it exits while we are still running.
            let alive_flag = Arc::clone(&guard_alive);
            let stop_flag = Arc::clone(&shutting_down);
            let ready_for_thread = ready_name;
            let stop_for_thread = stop_name.clone();
            arke_platform::spawn_thread("shellguard-watch", move || {
                let backoffs = [5u64, 15, 60];
                let mut attempt = 0usize;
                loop {
                    let _ = child.wait();
                    alive_flag.store(false, Ordering::Release);
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    // Guard died unexpectedly -> restore Explorer taskbar immediately!
                    let _ = restore_taskbar_now();
                    let wait_s = backoffs[attempt.min(backoffs.len() - 1)];
                    attempt = attempt.saturating_add(1);
                    for _ in 0..(wait_s * 4) {
                        if stop_flag.load(Ordering::Acquire) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    // SAFETY: `ready_ev` stays alive in this supervisor thread.
                    let _ = unsafe { ResetEvent(ready_ev.as_handle()) };
                    let Ok(next) = Command::new(&guard_exe)
                        .args([
                            "--beside",
                            &pid.to_string(),
                            &ready_for_thread,
                            &stop_for_thread,
                        ])
                        .creation_flags(CREATE_NO_WINDOW)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                    else {
                        continue;
                    };
                    child = next;
                    // SAFETY: `ready_ev` is a live synchronization event handle.
                    let ok = unsafe { WaitForSingleObject(ready_ev.as_handle(), 4_000) }
                        == WAIT_OBJECT_0;
                    alive_flag.store(ok, Ordering::Release);
                    if ok {
                        attempt = 0;
                    }
                }
            });
        }

        Self {
            mode: ShellMode::Beside,
            guard_alive,
            shutting_down,
            stop_event_name: stop_name,
            stop_event: Some(stop_ev),
        }
    }

    /// Whether `arke-shellguard` is confirmed alive and watching this host.
    #[must_use]
    pub(crate) fn is_guard_alive(&self) -> bool {
        self.guard_alive.load(Ordering::Acquire)
    }

    /// Current operating mode (`Beside` or `Shell`).
    #[must_use]
    pub(crate) const fn mode(&self) -> ShellMode {
        self.mode
    }

    /// Hides Explorer's taskbar and claims the bottom work-area strip (refused if guard is down).
    pub(crate) fn hide_explorer_taskbar(&self, bar_height_px: i32) -> io::Result<HideOutcome> {
        #[cfg(windows)]
        {
            let Some(mut world) =
                arke_shellguard::win::taskbar::WinHideWorld::new(self.is_guard_alive())
            else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "cannot locate shell-state.json directory",
                ));
            };
            let (pid, start_time) = arke_shellguard::win::procs::current_process_identity();
            TaskbarController::hide_and_claim(&mut world, pid, start_time, bar_height_px)
        }
        #[cfg(not(windows))]
        {
            let _ = (self, bar_height_px);
            Ok(HideOutcome::default())
        }
    }

    /// Restores Explorer's taskbar, auto-hide bitmask, and monitor work areas.
    pub(crate) fn restore_explorer_taskbar() -> io::Result<RestoreOutcome> {
        restore_taskbar_now()
    }
}

impl Drop for GuardBridge {
    fn drop(&mut self) {
        self.shutting_down.store(true, Ordering::Release);
        // Always restore taskbar / work areas BEFORE signaling the guard to stop.
        let _ = restore_taskbar_now();
        #[cfg(windows)]
        {
            let _ = &self.stop_event_name;
            if let Some(stop) = &self.stop_event {
                // SAFETY: `stop` is an owned event handle created by this process.
                let _ = unsafe { windows::Win32::System::Threading::SetEvent(stop.as_handle()) };
            }
        }
    }
}

/// Restores any pending Explorer taskbar / work-area / auto-hide mutations recorded on disk.
pub(crate) fn restore_taskbar_now() -> io::Result<RestoreOutcome> {
    #[cfg(windows)]
    {
        let Some(mut world) = arke_shellguard::win::taskbar::WinHideWorld::new(true) else {
            return Ok(RestoreOutcome::default());
        };
        TaskbarController::restore_all(&mut world)
    }
    #[cfg(not(windows))]
    {
        Ok(RestoreOutcome::default())
    }
}

/// Resolves the path to sibling `arke.exe` (for Win+E and Arke Files taskbar button).
#[must_use]
pub(crate) fn find_arke_exe() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    let name = "arke.exe";
    #[cfg(not(windows))]
    let name = "arke";

    if let Some(p) = arke_shellguard::paths::sibling_exe(name) {
        return Some(p);
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let candidate = std::path::PathBuf::from(local)
            .join("Programs")
            .join("Arke")
            .join("arke.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
