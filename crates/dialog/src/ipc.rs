// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Host-process side of the picker IPC: creates a local-only named pipe, spawns `arke.exe --pick
//! <pipe>`, verifies the connected client is the expected `arke.exe`, and pumps the calling
//! thread's Windows message queue while waiting for the response so the host app stays responsive.

use std::ffi::c_void;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, HMODULE, HWND, LocalFree,
    WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    GetTokenInformation, IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser,
    WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
    GetFileAttributesW, INVALID_FILE_ATTRIBUTES, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateEventW, GetCurrentProcess, GetCurrentProcessId, OpenProcess,
    OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, DispatchMessageW, MSG, MWMO_INPUTAVAILABLE,
    MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostQuitMessage, QS_ALLINPUT,
    TranslateMessage, WM_QUIT,
};
use windows::core::{HSTRING, Owned, PCWSTR, PWSTR};

use crate::proto::{
    ClientMsg, DialogSync, EXE_SIDECAR_FILE, PICK_PIPE_PREFIX, Request, Response, ServerMsg,
};

/// Maximum wait for `arke.exe` to connect to the picker pipe (even on a cold start).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Folder containing this loaded `arke_dialog.dll`.
fn own_dir() -> Option<PathBuf> {
    let mut module = HMODULE::default();
    // SAFETY: `own_dir` is a valid code address inside this module; UNCHANGED_REFCOUNT avoids
    // changing the DLL's reference count.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR((own_dir as *const c_void).cast::<u16>()),
            &raw mut module,
        )
    }
    .ok()?;
    let mut buf = vec![0u16; 32768];
    // SAFETY: `module` is valid and `buf` is writable for its full length.
    let len = unsafe { GetModuleFileNameW(Some(module), &mut buf) } as usize;
    if len == 0 {
        return None;
    }
    PathBuf::from(String::from_utf16_lossy(&buf[..len]))
        .parent()
        .map(Path::to_path_buf)
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an owned Win32 kernel handle closed once on drop.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Security descriptor built from an SDDL string and freed with `LocalFree` on drop.
struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: `self.0` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
        let _ = unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// Accepts only purely numeric SID strings (`S-1-5-21-...`) before interpolating into SDDL.
fn is_plain_sid(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("S-1-") else {
        return false;
    };
    !rest.is_empty()
        && s.len() <= 184
        && rest
            .split('-')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Returns the current process token's user SID string (shared between UAC elevated and standard
/// split tokens of the same logged-in user).
fn current_user_sid() -> Option<String> {
    let mut token = HANDLE::default();
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle that does not need closing.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: `token` is a valid out pointer; closed via `OwnedHandle` below.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) }.ok()?;
    let token = OwnedHandle(token);
    let mut len = 0u32;
    // SAFETY: first call only queries required buffer size; `len` is validated below.
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &raw mut len) };
    if len == 0 || len > 64 * 1024 {
        return None;
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buf` is 8-byte aligned and holds at least `len` writable bytes.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            len,
            &raw mut len,
        )
    }
    .ok()?;
    // SAFETY: `GetTokenInformation(TokenUser)` initialized a `TOKEN_USER` at the start of `buf`.
    let user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
    let mut text = PWSTR::null();
    // SAFETY: `user.User.Sid` is valid for the lifetime of `buf`; `text` is freed via `Owned`.
    unsafe { ConvertSidToStringSidW(user.User.Sid, &raw mut text) }.ok()?;
    // SAFETY: `ConvertSidToStringSidW` allocated `text` with `LocalAlloc`; freed once on drop.
    let owned_text = unsafe { Owned::new(HLOCAL(text.0.cast())) };
    // SAFETY: `text` is a valid NUL-terminated UTF-16 string until `owned_text` drops.
    let sid = unsafe { text.to_string() }.ok();
    drop(owned_text);
    sid.filter(|s| is_plain_sid(s))
}

/// Builds a security descriptor allowing SYSTEM, Administrators, and the current user's
/// Medium-Integrity `arke.exe` (even when this DLL runs inside an elevated Administrator app) to
/// connect to the picker pipe, while blocking Low-Integrity sandboxes and other users.
fn picker_pipe_sd() -> Option<SecurityDescriptor> {
    let sid = current_user_sid()?;
    let sddl = HSTRING::from(format!(
        "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{sid})S:(ML;;NW;;;ME)"
    ));
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` is a NUL-terminated UTF-16 string; `sd` is freed by `SecurityDescriptor`.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &sddl,
            SDDL_REVISION_1,
            &raw mut sd,
            None,
        )
    }
    .ok()?;
    Some(SecurityDescriptor(sd))
}

/// Creates the local-only picker named pipe, applying [`picker_pipe_sd`] so Medium-Integrity
/// `arke.exe` can connect even when the host app runs elevated; falls back to the process default
/// descriptor for Low-Integrity callers that cannot assign a Medium label.
fn create_picker_pipe(pipe_name: &HSTRING) -> OwnedHandle {
    let open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE;
    let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    if let Some(sd) = picker_pipe_sd() {
        let sa = SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
            lpSecurityDescriptor: sd.0.0,
            bInheritHandle: false.into(),
        };
        // SAFETY: `pipe_name` is valid UTF-16 and `sa` points to live `sd` for this call.
        let handle = unsafe {
            CreateNamedPipeW(
                pipe_name,
                open_mode,
                pipe_mode,
                1,
                64 << 10,
                64 << 10,
                0,
                Some(&raw const sa),
            )
        };
        if !handle.is_invalid() {
            return OwnedHandle(handle);
        }
    }
    // SAFETY: fallback using the calling process's default security descriptor.
    OwnedHandle(unsafe {
        CreateNamedPipeW(
            pipe_name,
            open_mode,
            pipe_mode,
            1,
            64 << 10,
            64 << 10,
            0,
            None,
        )
    })
}

/// Waits for `event` while pumping messages on the current UI thread.
/// Returns `false` on timeout, wait failure, or `WM_QUIT` (which is reposted).
fn pump_until(event: HANDLE, timeout: Option<Duration>) -> bool {
    let start = Instant::now();
    loop {
        let left = timeout.map(|limit| limit.saturating_sub(start.elapsed()));
        if left == Some(Duration::ZERO) {
            return false;
        }
        let ms = left.map_or(u32::MAX, |rem| {
            u32::try_from(rem.as_millis().min(u128::from(u32::MAX - 1))).unwrap_or(u32::MAX - 1)
        });
        // SAFETY: `event` is a valid manual-reset event handle.
        let wait = unsafe {
            MsgWaitForMultipleObjectsEx(Some(&[event]), ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if wait == WAIT_OBJECT_0 {
            return true;
        }
        if wait.0 == WAIT_OBJECT_0.0 + 1 {
            let mut msg = MSG::default();
            loop {
                // SAFETY: `msg` is a valid out pointer for PeekMessageW.
                let has = unsafe { PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE) }.as_bool();
                if !has {
                    break;
                }
                if msg.message == WM_QUIT {
                    #[expect(
                        clippy::cast_possible_wrap,
                        reason = "WM_QUIT wParam carries the exit code in its low i32 bits"
                    )]
                    let code = msg.wParam.0 as i32;
                    // SAFETY: reposts the quit code so the host app's outer loop exits cleanly.
                    unsafe { PostQuitMessage(code) };
                    return false;
                }
                // SAFETY: `msg` was just dequeued by PeekMessageW.
                let _ = unsafe { TranslateMessage(&raw const msg) };
                // SAFETY: `msg` was just dequeued by PeekMessageW.
                let _ = unsafe { DispatchMessageW(&raw const msg) };
            }
            continue;
        }
        return false;
    }
}

/// Cancels an in-flight overlapped operation and waits for completion before `ov` and its buffer
/// leave the stack, preventing use-after-return kernel writes on timeout or `WM_QUIT`.
fn abandon(pipe: HANDLE, ov: &OVERLAPPED) {
    let mut transferred = 0u32;
    // SAFETY: `pipe` and `ov` are valid and remain live until `GetOverlappedResult` completes.
    let _ = unsafe { CancelIoEx(pipe, Some(ov)) };
    // SAFETY: waits until the kernel is completely finished touching `ov` and its I/O buffer.
    let _ = unsafe { GetOverlappedResult(pipe, ov, &raw mut transferred, true) };
}

/// Performs an exact overlapped read or write of `buf`, pumping messages while pending.
fn io_exact(pipe: HANDLE, event: HANDLE, buf: &mut [u8], write: bool) -> bool {
    let mut done = 0usize;
    while done < buf.len() {
        let mut ov = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let mut n = 0u32;
        let res = if write {
            // SAFETY: `pipe`, `buf[done..]`, `n`, and `ov` stay alive until completion or `abandon`.
            unsafe {
                WriteFile(
                    pipe,
                    Some(&buf[done..]),
                    Some(&raw mut n),
                    Some(&raw mut ov),
                )
            }
        } else {
            // SAFETY: `pipe`, `buf[done..]`, `n`, and `ov` stay alive until completion or `abandon`.
            unsafe {
                ReadFile(
                    pipe,
                    Some(&mut buf[done..]),
                    Some(&raw mut n),
                    Some(&raw mut ov),
                )
            }
        };
        match res {
            Ok(()) => {}
            Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
                if !pump_until(event, None) {
                    abandon(pipe, &ov);
                    return false;
                }
                // SAFETY: `event` was signaled, so the overlapped operation has completed.
                if unsafe { GetOverlappedResult(pipe, &raw const ov, &raw mut n, false) }.is_err() {
                    return false;
                }
            }
            Err(_) => return false,
        }
        if n == 0 {
            return false;
        }
        done += n as usize;
    }
    true
}

/// 128-bit unguessable suffix for the pipe name so another local process cannot race-connect.
fn unguessable() -> String {
    use std::hash::{BuildHasher, Hasher};
    let half = |salt: u64| {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u64(salt);
        hasher.write_u128(Instant::now().elapsed().as_nanos());
        hasher.finish()
    };
    format!("{:016x}{:016x}", half(1), half(2))
}

/// Full executable path of the process connected to `pipe`.
fn client_image(pipe: HANDLE) -> Option<PathBuf> {
    let mut pid = 0u32;
    // SAFETY: `pipe` is a connected server pipe handle and `pid` is a valid out pointer.
    unsafe { GetNamedPipeClientProcessId(pipe, &raw mut pid) }.ok()?;
    // SAFETY: requests only limited query rights for `pid`.
    let proc =
        OwnedHandle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    let mut buf = vec![0u16; 1024];
    let mut len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
    // SAFETY: `proc.0` is valid, `buf` is writable for `len` u16 elements.
    unsafe {
        QueryFullProcessImageNameW(
            proc.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &raw mut len,
        )
    }
    .ok()?;
    Some(PathBuf::from(String::from_utf16_lossy(
        &buf[..len as usize],
    )))
}

/// Whether two paths refer to the same executable, resolving junctions/symlinks (e.g. Scoop).
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    let plain = |p: &Path| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_owned()
    };
    plain(a).eq_ignore_ascii_case(&plain(b))
}

/// Writes one length-prefixed JSON frame over an overlapped pipe while pumping Win32 messages.
fn write_frame<T: serde::Serialize>(pipe: HANDLE, event: HANDLE, msg: &T) -> bool {
    let mut out = Vec::new();
    if crate::proto::write_msg(&mut out, msg).is_err() {
        return false;
    }
    io_exact(pipe, event, &mut out, true)
}

/// Reads one length-prefixed JSON frame from an overlapped pipe while pumping Win32 messages.
fn read_frame<T: serde::de::DeserializeOwned>(pipe: HANDLE, event: HANDLE) -> Option<T> {
    let mut len_buf = [0u8; 4];
    if !io_exact(pipe, event, &mut len_buf, false) {
        return None;
    }
    let body_len = u32::from_le_bytes(len_buf) as usize;
    if body_len > (16 << 20) {
        return None;
    }
    let mut body = vec![0u8; body_len];
    if !io_exact(pipe, event, &mut body, false) {
        return None;
    }
    serde_json::from_slice(&body).ok()
}

/// Windows TrustedInstaller well-known service SID.
const TRUSTED_INSTALLER_SID: &str =
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

/// Returns `true` when the host process runs with an elevated (Administrator) token.
fn is_process_elevated() -> bool {
    let mut token = HANDLE::default();
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle that does not need closing.
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: `token` is a valid out pointer; closed via `OwnedHandle` below.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) }.is_err() {
        return false;
    }
    let token = OwnedHandle(token);
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0u32;
    // SAFETY: `elevation` is a valid buffer of `size_of::<TOKEN_ELEVATION>()` bytes.
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &raw mut len,
        )
    }
    .is_ok();
    ok && elevation.TokenIsElevated != 0
}

/// Verifies `path` is not a reparse point / junction and is owned by `Administrators`, `SYSTEM`,
/// or `TrustedInstaller`, preventing an elevated process from executing a user-writable binary.
fn is_admin_owned_path(path: &Path) -> bool {
    let wide = HSTRING::from(path.as_os_str());
    // SAFETY: `wide` is a NUL-terminated UTF-16 string.
    let attrs = unsafe { GetFileAttributesW(&wide) };
    if attrs == INVALID_FILE_ATTRIBUTES || (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return false;
    }
    let mut owner = PSID::default();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `wide` is a valid path; `sd` is freed via `SecurityDescriptor` below.
    let status = unsafe {
        GetNamedSecurityInfoW(
            &wide,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&raw mut owner),
            None,
            None,
            None,
            &raw mut sd,
        )
    };
    if status.is_err() || sd.0.is_null() {
        return false;
    }
    let _sd_guard = SecurityDescriptor(sd);
    if owner.0.is_null() {
        return false;
    }
    // SAFETY: `owner` points into `sd`, which stays alive for the rest of this function.
    let is_builtin_admin = unsafe { IsWellKnownSid(owner, WinBuiltinAdministratorsSid) }.as_bool();
    // SAFETY: `owner` points into `sd`, which stays alive for the rest of this function.
    let is_system = unsafe { IsWellKnownSid(owner, WinLocalSystemSid) }.as_bool();
    if is_builtin_admin || is_system {
        return true;
    }
    let mut text = PWSTR::null();
    // SAFETY: `owner` is valid; `text` is freed via `Owned`.
    if unsafe { ConvertSidToStringSidW(owner, &raw mut text) }.is_err() {
        return false;
    }
    // SAFETY: `ConvertSidToStringSidW` allocated `text` with `LocalAlloc`.
    let owned_text = unsafe { Owned::new(HLOCAL(text.0.cast())) };
    // SAFETY: `text` is a valid NUL-terminated UTF-16 string while `owned_text` is alive.
    let sid = unsafe { text.to_string() }.ok();
    drop(owned_text);
    sid.as_deref() == Some(TRUSTED_INSTALLER_SID)
}

/// Resolves `arke.exe` for `pick`, enforcing the admin-ownership boundary when elevated.
fn resolve_picker_exe(dir: &Path) -> Option<PathBuf> {
    if is_process_elevated() {
        // Security boundary: an elevated process must NEVER follow a sidecar file pointing to a
        // user-writable binary. Only launch a sibling `arke.exe` inside an admin-owned directory.
        let candidate = dir.join("arke.exe");
        if candidate.is_file() && is_admin_owned_path(dir) && is_admin_owned_path(&candidate) {
            return Some(candidate);
        }
        crate::log(&format!(
            "pick: refusing untrusted exe from elevated process in {}",
            dir.display()
        ));
        return None;
    }
    Some(dir.join("arke.exe"))
        .filter(|p| p.exists())
        .or_else(|| {
            std::fs::read_to_string(dir.join(EXE_SIDECAR_FILE))
                .ok()
                .map(|s| PathBuf::from(s.trim()))
                .filter(|p| p.exists())
        })
}

/// Sends `req` to `arke.exe --pick <pipe>`, handles live picker events on the calling STA thread
/// via `on_event`, and waits for the final [`Response`].
/// Returns `None` if Arke cannot be reached or fails, signaling the caller to fall back to
/// Windows' own `comdlg32.dll` dialog.
pub(crate) fn pick(
    req: &Request,
    _owner: HWND,
    mut on_event: impl FnMut(ClientMsg) -> DialogSync,
) -> Option<Response> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    // SAFETY: plain Win32 query with no preconditions.
    let pid = unsafe { GetCurrentProcessId() };
    let name = format!(
        "{PICK_PIPE_PREFIX}{pid}-{}-{}",
        SEQ.fetch_add(1, Ordering::Relaxed),
        unguessable()
    );

    let dir = own_dir()?;
    let Some(exe) = resolve_picker_exe(&dir) else {
        crate::log(&format!("pick: no arke.exe found from {}", dir.display()));
        return None;
    };

    let pipe_name = HSTRING::from(name.as_str());
    let pipe = create_picker_pipe(&pipe_name);
    if pipe.0.is_invalid() {
        return None;
    }

    // SAFETY: creates an unnamed manual-reset event handle.
    let event = OwnedHandle(unsafe { CreateEventW(None, true, false, None) }.ok()?);
    // Let Arke raise its picker window in front of the calling application.
    // SAFETY: plain Win32 foreground permission grant.
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };

    if let Err(err) = std::process::Command::new(&exe)
        .args(["--pick", &name])
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
    {
        crate::log(&format!("pick: cannot start {}: {err}", exe.display()));
        return None;
    }

    let mut ov = OVERLAPPED {
        hEvent: event.0,
        ..Default::default()
    };
    // SAFETY: `pipe.0` is an overlapped named pipe and `ov` remains valid until completion/abandon.
    match unsafe { ConnectNamedPipe(pipe.0, Some(&raw mut ov)) } {
        Ok(()) => {}
        Err(err) if err.code() == ERROR_PIPE_CONNECTED.to_hresult() => {}
        Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
            if !pump_until(event.0, Some(CONNECT_TIMEOUT)) {
                crate::log("pick: arke.exe did not connect in time");
                abandon(pipe.0, &ov);
                return None;
            }
        }
        Err(_) => return None,
    }

    match client_image(pipe.0) {
        Some(img) if same_file(&img, &exe) => {}
        other => {
            crate::log(&format!(
                "pick: unexpected pipe client ({other:?}); falling back to Windows dialog"
            ));
            return None;
        }
    }

    if !write_frame(pipe.0, event.0, req) {
        return None;
    }
    loop {
        let Some(msg) = read_frame::<ClientMsg>(pipe.0, event.0) else {
            crate::log("pick: answer did not arrive (pipe closed)");
            return None;
        };
        match msg {
            ClientMsg::Finish(resp) => {
                crate::log(&format!(
                    "pick: finished (ok={}, paths={}, windows={})",
                    resp.ok,
                    resp.paths.len(),
                    resp.windows
                ));
                return Some(resp);
            }
            live => {
                let sync = on_event(live);
                if !write_frame(pipe.0, event.0, &ServerMsg::Sync(sync)) {
                    crate::log("pick: failed to send live sync back to Arke");
                    return None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{create_picker_pipe, current_user_sid, is_plain_sid, picker_pipe_sd, same_file};
    use std::path::Path;
    use windows::core::HSTRING;

    #[test]
    fn same_file_handles_case_and_verbatim_prefix() {
        assert!(same_file(
            Path::new(r"C:\Windows\notepad.exe"),
            Path::new(r"\\?\c:\windows\NOTEPAD.EXE")
        ));
    }

    #[test]
    fn cross_il_pipe_sd_validates_sid_and_creates_pipe() {
        assert!(is_plain_sid(
            "S-1-5-21-1004336348-1177238915-682003330-1001"
        ));
        assert!(!is_plain_sid("S-1-5-18)(A;;GA;;;WD"));
        assert!(!is_plain_sid("WD"));
        let sid = current_user_sid().expect("current process user SID");
        assert!(is_plain_sid(&sid));
        assert!(picker_pipe_sd().is_some());

        let name = HSTRING::from(format!(
            r"\\.\pipe\arke-pick-sd-test-{}",
            std::process::id()
        ));
        let pipe = create_picker_pipe(&name);
        assert!(!pipe.0.is_invalid());
    }
}
