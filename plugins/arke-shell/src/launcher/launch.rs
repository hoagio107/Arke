//! Two-tier application launcher and session power actions.
//!
//! Avoids RustyFiles' Explorer-less pitfall (`ShellExecuteEx(shell:AppsFolder\...)` returning
//! `0x80040154` when `explorer.exe` is not running):
//! - Tier 1: Direct `.lnk` / `.exe` launch via `ShellExecuteW` (or `Command::spawn` for bare exes).
//! - Tier 2: UWP/MSIX AUMIDs run `IApplicationActivationManager::ActivateApplication` on a
//!   detached background thread with a strict **600 ms timeout**.

use std::io;
#[cfg(windows)]
use std::time::Duration;

/// System power action selectable from the App Launcher power menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PowerAction {
    /// Lock the current Windows workstation (`LockWorkStation`).
    Lock,
    /// Put the PC to sleep (`SetSuspendState`).
    Sleep,
    /// Restart Windows (`shutdown.exe /r /t 0`, requires user confirmation in UI).
    Restart,
    /// Shut down Windows (`shutdown.exe /s /t 0`, requires user confirmation in UI).
    Shutdown,
}

/// Launches `target` asynchronously off the UI thread.
pub(crate) fn launch_target_async(target: String, args: String, is_aumid: bool) {
    arke_platform::spawn_thread("shell-launch", move || {
        let _ = launch_target_sync(&target, &args, is_aumid);
    });
}

/// Launches `target` synchronously (must only be called from a background thread).
pub(crate) fn launch_target_sync(target: &str, args: &str, is_aumid: bool) -> io::Result<()> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty launch target",
        ));
    }
    #[cfg(windows)]
    {
        if is_aumid {
            return activate_aumid_with_timeout(trimmed, Duration::from_millis(600));
        }
        shell_execute_open(trimmed, args)
    }
    #[cfg(not(windows))]
    {
        let _ = (args, is_aumid);
        Ok(())
    }
}

/// Executes a session power action off the UI thread.
pub(crate) fn run_power_action_async(action: PowerAction) {
    arke_platform::spawn_thread("shell-power", move || {
        #[cfg(windows)]
        run_power_action_win(action);
        #[cfg(not(windows))]
        let _ = action;
    });
}

/// Launches `arke.exe` (or focuses it) in response to the taskbar button or `Win+E`.
pub(crate) fn launch_arke_files() {
    if let Some(exe) = crate::host::find_arke_exe() {
        launch_target_async(exe.to_string_lossy().into_owned(), String::new(), false);
    }
}

#[cfg(windows)]
fn shell_execute_open(target: &str, args: &str) -> io::Result<()> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, w};

    let wide_target = arke_core::wide(target);
    let wide_args = arke_core::wide(args);
    let args_ptr = if args.trim().is_empty() {
        PCWSTR::null()
    } else {
        PCWSTR(wide_args.as_ptr())
    };
    // SAFETY: `wide_target` and `wide_args` are NUL-terminated UTF-16 slices outliving the call.
    let res = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide_target.as_ptr()),
            args_ptr,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res.0 as usize) <= 32 {
        Err(io::Error::other(format!(
            "ShellExecuteW failed with code {}",
            res.0 as usize
        )))
    } else {
        Ok(())
    }
}

#[cfg(windows)]
fn activate_aumid_with_timeout(aumid: &str, timeout: Duration) -> io::Result<()> {
    let aumid_owned = aumid.to_owned();
    let (tx, rx) = flume::bounded(1);
    arke_platform::spawn_thread("shell-aumid", move || {
        let res = activate_aumid_com(&aumid_owned);
        let _ = tx.send(res);
    });
    match rx.recv_timeout(timeout) {
        Ok(res) => res,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "IApplicationActivationManager timed out after 600 ms",
        )),
    }
}

#[cfg(windows)]
fn activate_aumid_com(aumid: &str) -> io::Result<()> {
    use windows::Win32::System::Com::{
        CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::UI::Shell::{
        AO_NONE, ApplicationActivationManager, IApplicationActivationManager,
    };
    use windows::core::PCWSTR;

    // SAFETY: initializes COM STA on this dedicated worker thread; balanced with `CoUninitialize`.
    let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let res = (|| -> io::Result<()> {
        // SAFETY: creating standard system COM activation manager in STA.
        let mgr: IApplicationActivationManager =
            unsafe { CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER) }
                .map_err(io::Error::other)?;
        let wide = arke_core::wide(aumid);
        // SAFETY: `wide` is NUL-terminated UTF-16 and `mgr` is a live COM proxy.
        let _pid =
            unsafe { mgr.ActivateApplication(PCWSTR(wide.as_ptr()), PCWSTR::null(), AO_NONE) }
                .map_err(io::Error::other)?;
        Ok(())
    })();
    if com_ok {
        // SAFETY: balances the successful `CoInitializeEx` on this same thread.
        unsafe { CoUninitialize() };
    }
    res
}

#[cfg(windows)]
fn run_power_action_win(action: PowerAction) {
    use std::os::windows::process::CommandExt as _;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let sys32 = PathBuf::from(arke_shellguard::win::procs::windows_dir()).join("System32");
    match action {
        PowerAction::Lock => {
            // SAFETY: plain Win32 call with no pointer arguments.
            let _ = unsafe { windows::Win32::System::Shutdown::LockWorkStation() };
        }
        PowerAction::Sleep => {
            // SAFETY: standard Win32 suspend call with boolean parameters only.
            let _ = unsafe { windows::Win32::System::Power::SetSuspendState(false, false, false) };
        }
        PowerAction::Restart => {
            let _ = Command::new(sys32.join("shutdown.exe"))
                .args(["/r", "/t", "0"])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
        PowerAction::Shutdown => {
            let _ = Command::new(sys32.join("shutdown.exe"))
                .args(["/s", "/t", "0"])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }
}
