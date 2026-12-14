//! Win32 emergency panic hotkey (`Ctrl+Alt+Shift+Esc`), `Beside` mode event monitor, and
//! `Shell` mode watchdog OS runner.

use std::io;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, GetExitCodeProcess, OpenEventW, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    SYNCHRONIZATION_SYNCHRONIZE, SetEvent, TerminateProcess, WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey, UnregisterHotKey, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, QS_HOTKEY, QS_POSTMESSAGE,
    QS_SENDMESSAGE, WM_ENDSESSION, WM_HOTKEY, WM_QUERYENDSESSION,
};
use windows::core::{Owned, PCWSTR};

use crate::beside::{BesideArgs, BesideExit, BesideWorld};
use crate::machine::{EXPLORER_WAIT_MS, Millis};
use crate::paths::{self, SHELL_EXE_NAME};
use crate::statefile::{self, ShellStateFile};
use crate::sys::{GuardSys, HostWaitEvent};
use crate::tbctl::TaskbarController;
use crate::win::taskbar::WinHideWorld;
use crate::win::{procs, registry};

const PANIC_HOTKEY_ID: i32 = 0x4152; // "AR"

fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// RAII registration of the global `Ctrl+Alt+Shift+Esc` emergency escape hotkey on this thread.
struct PanicHotkey {
    registered: bool,
}

impl PanicHotkey {
    fn register() -> Self {
        let mods = MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT;
        // SAFETY: registering a thread-scoped hotkey (`hwnd = None`) with valid modifiers and VK.
        let ok =
            unsafe { RegisterHotKey(None, PANIC_HOTKEY_ID, mods, u32::from(VK_ESCAPE.0)) }.is_ok();
        Self { registered: ok }
    }
}

impl Drop for PanicHotkey {
    fn drop(&mut self) {
        if self.registered {
            // SAFETY: unregisters the hotkey registered on this same thread in `register()`.
            let _ = unsafe { UnregisterHotKey(None, PANIC_HOTKEY_ID) };
        }
    }
}

/// Drains pending thread messages, returning `Some(true)` on `WM_HOTKEY` (panic), `Some(false)` on
/// session end, or `None` otherwise.
fn poll_thread_messages() -> Option<bool> {
    let mut msg = MSG::default();
    loop {
        // SAFETY: `msg` is a valid writable `MSG` struct on the stack.
        let has = unsafe { PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE) }.as_bool();
        if !has {
            return None;
        }
        if msg.message == WM_HOTKEY && msg.wParam.0 == PANIC_HOTKEY_ID as usize {
            return Some(true);
        }
        if msg.message == WM_ENDSESSION || msg.message == WM_QUERYENDSESSION {
            return Some(false);
        }
    }
}

/// Restores any pending taskbar / work-area / auto-hide / minimized-metrics mutations on disk.
pub fn restore_desktop_state_now() -> bool {
    let Some(mut world) = WinHideWorld::new(true) else {
        return false;
    };
    TaskbarController::restore_all(&mut world).is_ok()
}

/// Real Win32 [`BesideWorld`] watching one `arke-shell` PID plus ready/stop named events and the
/// emergency panic hotkey.
pub struct WinBesideWorld {
    host_handle: Option<Owned<HANDLE>>,
    ready_handle: Option<Owned<HANDLE>>,
    stop_handle: Option<Owned<HANDLE>>,
    state_path: Option<PathBuf>,
    _hotkey: PanicHotkey,
}

impl WinBesideWorld {
    /// Opens handles to `<host_pid>`, `<ready_event>`, and `<stop_event>` and registers
    /// `Ctrl+Alt+Shift+Esc`.
    #[must_use]
    pub fn open(args: &BesideArgs) -> Self {
        let hotkey = PanicHotkey::register();
        let host_handle = open_process_owned(args.host_pid);
        let ready_handle = open_event_owned(&args.ready_event, EVENT_MODIFY_STATE.0);
        let stop_handle = open_event_owned(&args.stop_event, SYNCHRONIZATION_SYNCHRONIZE.0);
        Self {
            host_handle,
            ready_handle,
            stop_handle,
            state_path: paths::state_file_path(),
            _hotkey: hotkey,
        }
    }
}

fn open_process_owned(pid: u32) -> Option<Owned<HANDLE>> {
    if pid == 0 {
        return None;
    }
    // SAFETY: plain Win32 process open; returns a fresh handle on success.
    let raw = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        )
    }
    .ok()?;
    // SAFETY: `raw` is exclusively owned by this `Owned<HANDLE>`.
    Some(unsafe { Owned::new(raw) })
}

fn open_event_owned(name: &str, access: u32) -> Option<Owned<HANDLE>> {
    let wide = to_wide_nul(name);
    // SAFETY: `wide` is NUL-terminated UTF-16 for the duration of `OpenEventW`.
    let raw = unsafe {
        OpenEventW(
            windows::Win32::System::Threading::SYNCHRONIZATION_ACCESS_RIGHTS(access),
            false,
            PCWSTR(wide.as_ptr()),
        )
    }
    .ok()?;
    // SAFETY: `raw` is exclusively owned by this `Owned<HANDLE>`.
    Some(unsafe { Owned::new(raw) })
}

impl BesideWorld for WinBesideWorld {
    fn signal_ready(&mut self) -> bool {
        if self.host_handle.is_none() || self.stop_handle.is_none() {
            return false;
        }
        let Some(ready) = &self.ready_handle else {
            return false;
        };
        // SAFETY: `ready` was opened with `EVENT_MODIFY_STATE`.
        unsafe { SetEvent(**ready) }.is_ok()
    }

    fn wait_until_exit(&mut self) -> BesideExit {
        let (Some(stop), Some(host)) = (&self.stop_handle, &self.host_handle) else {
            return BesideExit::AttachFailed;
        };
        let handles = [**stop, **host];
        let mask = QS_HOTKEY | QS_POSTMESSAGE | QS_SENDMESSAGE;
        loop {
            // SAFETY: `handles` contains two live waitable handles owned by `self`.
            let wait = unsafe { MsgWaitForMultipleObjects(Some(&handles), false, 500, mask) };
            if wait == WAIT_OBJECT_0 {
                return BesideExit::GracefulStop;
            }
            if wait.0 == WAIT_OBJECT_0.0 + 1 {
                return BesideExit::HostDied;
            }
            if wait.0 == WAIT_OBJECT_0.0 + handles.len() as u32
                && let Some(is_panic) = poll_thread_messages()
            {
                return if is_panic {
                    BesideExit::PanicHotkey
                } else {
                    BesideExit::GracefulStop
                };
            }
        }
    }

    fn kill_host(&mut self) {
        if let Some(host) = &self.host_handle {
            // SAFETY: `host` was opened with `PROCESS_TERMINATE`.
            let _ = unsafe { TerminateProcess(**host, 1) };
            // SAFETY: `host` was opened with `PROCESS_SYNCHRONIZE`.
            let _ = unsafe { WaitForSingleObject(**host, 3_000) };
        }
    }

    fn restore_desktop_state(&mut self) -> bool {
        restore_desktop_state_now()
    }

    fn has_pending_restore(&self) -> bool {
        self.state_path
            .as_ref()
            .and_then(|p| statefile::load(p).ok())
            .is_some_and(|s| s.pending_restore)
    }
}

/// Real Win32 [`GuardSys`] executing `--shell` mode under `Winlogon\Shell`.
pub struct WinGuardSys {
    state_path: PathBuf,
    host_exe: Option<PathBuf>,
    child: Option<Child>,
    child_handle: Option<Owned<HANDLE>>,
    ready_event: Option<Owned<HANDLE>>,
    ready_event_name: String,
    _hotkey: PanicHotkey,
}

impl WinGuardSys {
    /// Creates a new [`WinGuardSys`] resolving `arke-shell.exe` beside `arke-shellguard.exe`.
    #[must_use]
    pub fn new() -> Option<Self> {
        let state_path = paths::state_file_path()?;
        let host_exe = paths::sibling_exe(SHELL_EXE_NAME);
        let ready_event_name = format!("Local\\ArkeShellGuardReady-{}", std::process::id());
        let hotkey = PanicHotkey::register();
        Some(Self {
            state_path,
            host_exe,
            child: None,
            child_handle: None,
            ready_event: None,
            ready_event_name,
            _hotkey: hotkey,
        })
    }

    fn read_exit_code(&mut self) -> i32 {
        if let Some(child) = &mut self.child
            && let Ok(Some(status)) = child.try_wait()
        {
            self.child = None;
            self.child_handle = None;
            return status.code().unwrap_or(1);
        }
        if let Some(handle) = &self.child_handle {
            let mut code = 0u32;
            // SAFETY: `handle` has query rights and `code` is a valid out-pointer.
            if unsafe { GetExitCodeProcess(**handle, &raw mut code) }.is_ok() {
                self.child = None;
                self.child_handle = None;
                return code.cast_signed();
            }
        }
        1
    }
}

impl GuardSys for WinGuardSys {
    fn now_ms(&self) -> Millis {
        procs::now_ms()
    }

    fn is_safe_mode(&self) -> bool {
        procs::is_safe_mode()
    }

    fn is_shift_held(&self) -> bool {
        procs::is_shift_held()
    }

    fn load_state(&self) -> io::Result<ShellStateFile> {
        statefile::load(&self.state_path)
    }

    fn save_state(&mut self, state: &ShellStateFile) -> io::Result<()> {
        statefile::save(&self.state_path, state)
    }

    fn spawn_host(&mut self) -> bool {
        let Some(exe) = &self.host_exe else {
            return false;
        };
        let wide_name = to_wide_nul(&self.ready_event_name);
        // SAFETY: `wide_name` is NUL-terminated UTF-16; manual-reset initially unsignaled event.
        let Ok(raw_ev) = (unsafe { CreateEventW(None, true, false, PCWSTR(wide_name.as_ptr())) })
        else {
            return false;
        };
        // SAFETY: `raw_ev` is a new handle owned exclusively by this struct.
        self.ready_event = Some(unsafe { Owned::new(raw_ev) });

        let Ok(child) = Command::new(exe)
            .args(["--shell", "--ready-event", &self.ready_event_name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        let pid = child.id();
        self.child = Some(child);
        self.child_handle = open_process_owned(pid);
        self.child_handle.is_some()
    }

    fn kill_host(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.child = None;
        self.child_handle = None;
    }

    fn wait_backoff(&mut self, delay_ms: Millis) -> HostWaitEvent {
        let deadline = Instant::now() + Duration::from_millis(delay_ms);
        let mask = QS_HOTKEY | QS_POSTMESSAGE | QS_SENDMESSAGE;
        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            let slice_ms = u32::try_from(rem.as_millis()).unwrap_or(200).min(200);
            // SAFETY: waiting on thread message queue with zero handles and bounded timeout.
            let _ = unsafe { MsgWaitForMultipleObjects(None, false, slice_ms, mask) };
            if let Some(is_panic) = poll_thread_messages() {
                return if is_panic {
                    HostWaitEvent::PanicHotkey
                } else {
                    HostWaitEvent::SessionEnding
                };
            }
        }
        HostWaitEvent::BackoffElapsed
    }

    fn wait_starting(&mut self, deadline_ms: Millis) -> HostWaitEvent {
        let (Some(ready), Some(host)) = (&self.ready_event, &self.child_handle) else {
            return HostWaitEvent::ReadyTimeout;
        };
        let handles = [**ready, **host];
        let mask = QS_HOTKEY | QS_POSTMESSAGE | QS_SENDMESSAGE;
        let deadline = Instant::now() + Duration::from_millis(deadline_ms);
        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            let slice_ms = u32::try_from(rem.as_millis()).unwrap_or(250).min(250);
            // SAFETY: `handles` holds two live handles owned by `self`.
            let wait = unsafe { MsgWaitForMultipleObjects(Some(&handles), false, slice_ms, mask) };
            if wait == WAIT_OBJECT_0 {
                return HostWaitEvent::Ready;
            }
            if wait.0 == WAIT_OBJECT_0.0 + 1 {
                return HostWaitEvent::Exited(self.read_exit_code());
            }
            if wait != WAIT_TIMEOUT
                && let Some(is_panic) = poll_thread_messages()
            {
                return if is_panic {
                    HostWaitEvent::PanicHotkey
                } else {
                    HostWaitEvent::SessionEnding
                };
            }
        }
        HostWaitEvent::ReadyTimeout
    }

    fn wait_running(&mut self, tick_ms: Millis) -> HostWaitEvent {
        let Some(host) = &self.child_handle else {
            return HostWaitEvent::Exited(1);
        };
        let handles = [**host];
        let mask = QS_HOTKEY | QS_POSTMESSAGE | QS_SENDMESSAGE;
        let deadline = Instant::now() + Duration::from_millis(tick_ms);
        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            let slice_ms = u32::try_from(rem.as_millis()).unwrap_or(250).min(250);
            // SAFETY: `handles` holds one live process handle owned by `self`.
            let wait = unsafe { MsgWaitForMultipleObjects(Some(&handles), false, slice_ms, mask) };
            if wait == WAIT_OBJECT_0 {
                return HostWaitEvent::Exited(self.read_exit_code());
            }
            if wait != WAIT_TIMEOUT
                && let Some(is_panic) = poll_thread_messages()
            {
                return if is_panic {
                    HostWaitEvent::PanicHotkey
                } else {
                    HostWaitEvent::SessionEnding
                };
            }
        }
        // Host remained alive through the tick.
        HostWaitEvent::HealthTick { responsive: true }
    }

    fn restore_desktop_state(&mut self) -> bool {
        restore_desktop_state_now()
    }

    fn clear_hkcu_shell(&mut self) -> bool {
        registry::clear_hkcu_shell().is_ok()
    }

    fn start_explorer(&mut self) -> bool {
        procs::start_explorer_and_wait(EXPLORER_WAIT_MS)
    }
}
