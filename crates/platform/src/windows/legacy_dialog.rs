// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Windows `SetWinEventHook` watcher for pre-Vista Open/Save (`OldDialog`) and
//! `SHBrowseForFolderW` (`TreeDialog`) dialogs.
//!
//! Runs on one dedicated background thread with a Win32 message loop; no code is ever injected
//! into other processes. Every FFI callback is panic-guarded and every `unsafe` block isolates
//! a single Win32 call with a `// SAFETY:` justification.

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::{
    CB_GETCOUNT, CB_GETCURSEL, CB_GETLBTEXT, CB_GETLBTEXTLEN, CB_SETCURSEL, CBN_SELCHANGE,
    DispatchMessageW, EVENT_OBJECT_SHOW, EnumChildWindows, GW_OWNER, GetClassNameW, GetDlgCtrlID,
    GetDlgItem, GetMessageW, GetWindow, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IDCANCEL, IDOK, IsWindow, IsWindowVisible, MSG, OBJID_WINDOW,
    PostMessageW, PostThreadMessageW, SMTO_ABORTIFHUNG, SW_HIDE, SW_SHOW, SendMessageTimeoutW,
    SetForegroundWindow, SetWindowTextW, ShowWindow, TranslateMessage, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_APP, WM_CLOSE, WM_COMMAND, WM_QUIT,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use crate::legacy_dialog::{
    LegacyDialogAsk, LegacyDialogKind, LegacyDialogReply, app_is_excluded, format_old_dialog_paths,
    infer_legacy_mode, parse_legacy_filter_label, strip_mnemonic,
};

/// Custom thread message posted by the WinEvent hook when a candidate `#32770` window shows.
const WM_LEGACY_SHOW: u32 = WM_APP + 0x41;

/// Standard `comdlg32` control IDs on pre-Vista Open/Save dialogs.
const IDC_FILE_EDIT_OLD: i32 = 0x480;
const IDC_FILE_COMBO_EX: i32 = 0x47C;
const IDC_FILTER_COMBO: i32 = 0x470;
/// Standard `SHBrowseForFolderW` edit box ID (`BIF_EDITBOX`).
const IDC_BROWSE_EDIT: i32 = 0x3748;
/// Cap on filter combobox items read from an untrusted host dialog.
const MAX_FILTERS: usize = 200;
/// Timeout for cross-process `SendMessageTimeoutW` calls so a hung app never stalls the watcher.
const MSG_TIMEOUT_MS: u32 = 400;

struct WatcherState {
    thread_id: u32,
}

static RUNNING: Mutex<Option<WatcherState>> = Mutex::new(None);
static WATCHER_TID: AtomicU32 = AtomicU32::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Starts or stops the out-of-process legacy dialog watcher thread.
pub(crate) fn set_enabled(
    enabled: bool,
    excluded_apps_path: Option<PathBuf>,
    on_ask: flume::Sender<LegacyDialogAsk>,
) {
    if !enabled {
        stop();
        return;
    }
    let mut guard = RUNNING.lock();
    if guard.is_some() {
        return;
    }
    let (ready_tx, ready_rx) = flume::bounded::<u32>(1);
    crate::spawn_thread("arke-legacy-dialog", move || {
        watcher_thread(excluded_apps_path, on_ask, ready_tx);
    });
    if let Ok(tid) = ready_rx.recv_timeout(Duration::from_secs(2))
        && tid != 0
    {
        *guard = Some(WatcherState { thread_id: tid });
    }
}

/// Stops the legacy dialog watcher thread cleanly.
pub(crate) fn stop() {
    ACTIVE.store(false, Ordering::Release);
    let state = RUNNING.lock().take();
    if let Some(state) = state {
        // SAFETY: `state.thread_id` is the watcher thread's Win32 ID; posting `WM_QUIT` exits its
        // message loop cleanly (safe no-op if the thread already exited).
        let _ = unsafe { PostThreadMessageW(state.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
    }
}

fn env_bypass() -> bool {
    std::env::var("ARKE_WINDOWS_DIALOG").is_ok_and(|v| {
        let t = v.trim();
        t == "1"
            || t.eq_ignore_ascii_case("true")
            || t.eq_ignore_ascii_case("yes")
            || t.eq_ignore_ascii_case("on")
    })
}

fn shift_held() -> bool {
    // SAFETY: `GetAsyncKeyState` is a thread-safe Win32 query with no pointer arguments.
    let state = unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) };
    (state as u16 & 0x8000) != 0
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    let _ = std::panic::catch_unwind(|| {
        if event != EVENT_OBJECT_SHOW
            || id_object != OBJID_WINDOW.0
            || id_child != 0
            || hwnd.0.is_null()
            || !ACTIVE.load(Ordering::Acquire)
        {
            return;
        }
        if class_name(hwnd) != "#32770" {
            return;
        }
        let tid = WATCHER_TID.load(Ordering::Acquire);
        if tid != 0 {
            // SAFETY: Posts an integer `HWND` to our own watcher thread's message loop.
            let _ = unsafe {
                PostThreadMessageW(tid, WM_LEGACY_SHOW, WPARAM(hwnd.0 as usize), LPARAM(0))
            };
        }
    });
}

fn watcher_thread(
    excluded_apps_path: Option<PathBuf>,
    on_ask: flume::Sender<LegacyDialogAsk>,
    ready_tx: flume::Sender<u32>,
) {
    // SAFETY: `GetCurrentThreadId` has no preconditions.
    let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    WATCHER_TID.store(tid, Ordering::Release);
    ACTIVE.store(true, Ordering::Release);

    // SAFETY: Installs an out-of-context WinEvent hook (`WINEVENT_OUTOFCONTEXT`, zero DLL
    // injection) on this thread's message loop and unhooks it unconditionally before return.
    let hook = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_SHOW,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook.is_invalid() {
        ACTIVE.store(false, Ordering::Release);
        WATCHER_TID.store(0, Ordering::Release);
        let _ = ready_tx.send(0);
        return;
    }
    let _ = ready_tx.send(tid);

    let mut seen: HashSet<isize> = HashSet::new();
    let mut msg = MSG::default();
    loop {
        // SAFETY: Standard Win32 message loop for the hook thread; `&raw mut msg` is valid.
        let got = unsafe { GetMessageW(&raw mut msg, None, 0, 0) };
        if got.0 <= 0 {
            break;
        }
        if msg.message == WM_LEGACY_SHOW {
            let raw = msg.wParam.0.cast_signed();
            seen.retain(|&h| is_window(HWND(h as *mut core::ffi::c_void)));
            if seen.insert(raw) {
                let excluded = excluded_apps_path.clone();
                let tx = on_ask.clone();
                // Handle each dialog on a short-lived worker thread so the WinEvent message loop
                // stays responsive and never stalls waiting for the user's picker interaction.
                crate::spawn_thread("legacy-dialog-handle", move || {
                    let hwnd = HWND(raw as *mut core::ffi::c_void);
                    handle_candidate(hwnd, excluded.as_deref(), &tx);
                });
            }
            continue;
        }
        // SAFETY: `msg` was just retrieved by `GetMessageW`.
        let _ = unsafe { TranslateMessage(&raw const msg) };
        // SAFETY: `msg` was just retrieved by `GetMessageW`.
        let _ = unsafe { DispatchMessageW(&raw const msg) };
    }

    ACTIVE.store(false, Ordering::Release);
    WATCHER_TID.store(0, Ordering::Release);
    // SAFETY: `hook` is valid and owned exclusively by this thread.
    let _ = unsafe { UnhookWinEvent(hook) };
}

/// Ensures a hidden native dialog is always shown again if interception aborts unexpectedly.
struct RestoreVisibilityGuard {
    hwnd: HWND,
    armed: bool,
}

impl RestoreVisibilityGuard {
    fn hide(hwnd: HWND) -> Self {
        // SAFETY: `hwnd` was verified to be an existing dialog window.
        let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
        Self { hwnd, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RestoreVisibilityGuard {
    fn drop(&mut self) {
        if self.armed && is_window(self.hwnd) {
            // SAFETY: Restores visibility of the native dialog so the host app is never deadlocked.
            let _ = unsafe { ShowWindow(self.hwnd, SW_SHOW) };
            // SAFETY: Brings the restored dialog back to the foreground.
            let _ = unsafe { SetForegroundWindow(self.hwnd) };
        }
    }
}

#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "tracks independent Win32 child control flags discovered during EnumChildWindows"
)]
struct ChildScan {
    has_modern_dui: bool,
    has_shell_def_view: bool,
    has_tree_view: bool,
    has_ok: bool,
    has_cancel: bool,
    file_edit: Option<HWND>,
    filter_combo: Option<HWND>,
    browse_edit: Option<HWND>,
}

unsafe extern "system" fn enum_child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let result = std::panic::catch_unwind(|| {
        // SAFETY: `lparam` points to our stack-allocated `ChildScan` for the duration of
        // `EnumChildWindows`.
        let scan = unsafe { &mut *(lparam.0 as *mut ChildScan) };
        let cls = class_name(hwnd);
        // SAFETY: `GetDlgCtrlID` safely queries a child window's control ID.
        let id = unsafe { GetDlgCtrlID(hwnd) };
        match cls.as_str() {
            "DUIViewWndClassName" => scan.has_modern_dui = true,
            "SHELLDLL_DefView" => scan.has_shell_def_view = true,
            "SysTreeView32" | "SHBrowseForFolder ShellNameSpace Control" => {
                scan.has_tree_view = true;
            }
            "Edit" => {
                if id == IDC_BROWSE_EDIT {
                    scan.browse_edit = Some(hwnd);
                } else if id == IDC_FILE_EDIT_OLD {
                    scan.file_edit = Some(hwnd);
                } else if scan.browse_edit.is_none() && scan.has_tree_view {
                    scan.browse_edit = Some(hwnd);
                }
            }
            "ComboBoxEx32" if id == IDC_FILE_COMBO_EX => {
                // Find the inner `Edit` inside `ComboBoxEx32` when present.
                if let Some(inner) = find_descendant_edit(hwnd) {
                    scan.file_edit = Some(inner);
                } else {
                    scan.file_edit = Some(hwnd);
                }
            }
            "ComboBox" if id == IDC_FILTER_COMBO => {
                scan.filter_combo = Some(hwnd);
            }
            _ => {}
        }
        if id == IDOK.0 {
            scan.has_ok = true;
        } else if id == IDCANCEL.0 {
            scan.has_cancel = true;
        }
    });
    BOOL::from(result.is_ok())
}

fn find_descendant_edit(parent: HWND) -> Option<HWND> {
    unsafe extern "system" fn proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ok = std::panic::catch_unwind(|| {
            if class_name(hwnd) == "Edit" {
                // SAFETY: `lparam` points to `Option<HWND>` on our stack frame.
                let slot = unsafe { &mut *(lparam.0 as *mut Option<HWND>) };
                *slot = Some(hwnd);
                return false;
            }
            true
        });
        BOOL::from(ok.unwrap_or(false))
    }
    let mut found: Option<HWND> = None;
    let ptr = (&raw mut found) as isize;
    // SAFETY: `EnumChildWindows` synchronously invokes `proc` before returning, so `found` stays
    // valid throughout the call.
    let _ = unsafe { EnumChildWindows(Some(parent), Some(proc), LPARAM(ptr)) };
    found
}

fn scan_children(hwnd: HWND) -> ChildScan {
    let mut scan = ChildScan::default();
    let ptr = (&raw mut scan) as isize;
    // SAFETY: `EnumChildWindows` is synchronous; `scan` remains valid for the entire call.
    let _ = unsafe { EnumChildWindows(Some(hwnd), Some(enum_child_proc), LPARAM(ptr)) };
    scan
}

fn handle_candidate(
    hwnd: HWND,
    excluded_apps_path: Option<&Path>,
    on_ask: &flume::Sender<LegacyDialogAsk>,
) {
    if env_bypass() || shift_held() || !is_window(hwnd) || !is_visible(hwnd) {
        return;
    }
    let Some((pid, app_name)) = process_info(hwnd) else {
        return;
    };
    if pid == std::process::id() {
        return;
    }
    if let Some(path) = excluded_apps_path
        && let Ok(text) = std::fs::read_to_string(path)
        && app_is_excluded(&app_name, &text)
    {
        return;
    }

    // Give pre-Vista dialogs a tiny moment to finish laying out child controls.
    let mut scan = scan_children(hwnd);
    if !scan.has_modern_dui && !scan.has_shell_def_view && !scan.has_tree_view {
        std::thread::sleep(Duration::from_millis(45));
        if !is_window(hwnd) || !is_visible(hwnd) {
            return;
        }
        scan = scan_children(hwnd);
    }

    // Modern Vista+ `IFileDialog` is handled by `arke_dialog.dll`; never interfere with it.
    if scan.has_modern_dui || !scan.has_ok || !scan.has_cancel {
        return;
    }

    let title = window_text(hwnd);
    let ok_label = dlg_item(hwnd, IDOK.0).map_or_default(|h| strip_mnemonic(&window_text(h)));

    let (kind, target_edit, filters, filter_index, initial_name) = if scan.has_shell_def_view
        && let (Some(edit), Some(combo)) = (scan.file_edit, scan.filter_combo)
    {
        let (filters, filter_index) = read_combo_filters(combo);
        let initial_name = window_text(edit);
        let kind = infer_legacy_mode(&title, &ok_label);
        (kind, edit, filters, filter_index, initial_name)
    } else if scan.has_tree_view
        && scan.filter_combo.is_none()
        && let Some(edit) = scan.browse_edit
    {
        let initial_name = window_text(edit);
        (
            LegacyDialogKind::BrowseFolder,
            edit,
            Vec::new(),
            1,
            initial_name,
        )
    } else {
        return;
    };

    // Hide the native dialog safely; guard guarantees restoration on error or fallback.
    let mut guard = RestoreVisibilityGuard::hide(hwnd);
    // SAFETY: `GetWindow(hwnd, GW_OWNER)` safely reads the owner window handle.
    let owner = unsafe { GetWindow(hwnd, GW_OWNER) }
        .ok()
        .map_or(0, |h| h.0 as isize);
    let initial_dir = Path::new(initial_name.trim())
        .is_dir()
        .then(|| PathBuf::from(initial_name.trim()));

    let (reply_tx, reply_rx) = flume::bounded::<LegacyDialogReply>(1);
    let ask = LegacyDialogAsk {
        kind,
        owner,
        app_name,
        title,
        ok_label,
        initial_name,
        initial_dir,
        filters,
        filter_index,
        reply: reply_tx,
    };
    if on_ask.send(ask).is_err() {
        return;
    }

    let Ok(reply) = reply_rx.recv() else {
        return;
    };
    if !is_window(hwnd) {
        guard.disarm();
        return;
    }

    apply_legacy_reply(
        hwnd,
        kind,
        target_edit,
        scan.filter_combo,
        filter_index,
        reply,
        &mut guard,
    );
}

fn apply_legacy_reply(
    hwnd: HWND,
    kind: LegacyDialogKind,
    target_edit: HWND,
    filter_combo: Option<HWND>,
    initial_filter: u32,
    reply: LegacyDialogReply,
    guard: &mut RestoreVisibilityGuard,
) {
    match reply {
        LegacyDialogReply::Fallback => {
            // `guard` drop restores visibility and foreground cleanly.
        }
        LegacyDialogReply::Cancel => {
            guard.disarm();
            post_dialog_button(hwnd, IDCANCEL.0);
            std::thread::sleep(Duration::from_millis(250));
            if is_window(hwnd) {
                // SAFETY: Fallback close message if `IDCANCEL` was ignored by a custom dialog proc.
                let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            }
        }
        LegacyDialogReply::Picked {
            paths,
            filter_index: picked_filter,
        } => {
            if let Some(combo) = filter_combo
                && picked_filter > 0
                && picked_filter != initial_filter
            {
                select_combo_item(hwnd, combo, picked_filter.saturating_sub(1));
            }
            let text = match kind {
                LegacyDialogKind::BrowseFolder => paths
                    .first()
                    .map_or_default(|p| p.to_string_lossy().into_owned()),
                LegacyDialogKind::OldOpen | LegacyDialogKind::OldSave => {
                    format_old_dialog_paths(&paths)
                }
            };
            if text.is_empty() {
                return;
            }
            set_window_text(target_edit, &text);
            post_dialog_button(hwnd, IDOK.0);
            // Wait briefly for the host dialog to accept and close; if it stays open (e.g. a
            // custom overwrite/validation message), let the guard restore it so the user sees it.
            let deadline = Instant::now() + Duration::from_millis(600);
            while Instant::now() < deadline {
                if !is_window(hwnd) {
                    guard.disarm();
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

fn is_window(hwnd: HWND) -> bool {
    // SAFETY: `IsWindow` accepts any `HWND` and safely returns whether it still exists.
    unsafe { IsWindow(Some(hwnd)).as_bool() }
}

fn is_visible(hwnd: HWND) -> bool {
    // SAFETY: `IsWindowVisible` is safe for any valid `HWND`.
    unsafe { IsWindowVisible(hwnd).as_bool() }
}

fn dlg_item(hwnd: HWND, id: i32) -> Option<HWND> {
    // SAFETY: `GetDlgItem` safely returns `Err` when the control ID is absent.
    unsafe { GetDlgItem(Some(hwnd), id) }.ok()
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    // SAFETY: `buf` is a writable UTF-16 slice passed with its exact length.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

fn window_text(hwnd: HWND) -> String {
    // SAFETY: `GetWindowTextLengthW` returns the UTF-16 length (0 on empty or error).
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 || len > 4096 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize) + 1];
    // SAFETY: `buf` has capacity `len + 1` for the null-terminated title.
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..copied as usize])
}

fn set_window_text(hwnd: HWND, text: &str) {
    let wide = arke_core::wide(text);
    // SAFETY: `wide` is null-terminated UTF-16 valid for the duration of `SetWindowTextW`.
    let _ = unsafe { SetWindowTextW(hwnd, PCWSTR(wide.as_ptr())) };
}

fn send_timeout(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<usize> {
    let mut result = 0usize;
    // SAFETY: `SendMessageTimeoutW` bounds cross-process waits to `MSG_TIMEOUT_MS`.
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            msg,
            wparam,
            lparam,
            SMTO_ABORTIFHUNG,
            MSG_TIMEOUT_MS,
            Some(&raw mut result),
        )
    };
    (ok.0 != 0).then_some(result)
}

fn read_combo_filters(combo: HWND) -> (Vec<(String, String)>, u32) {
    let count = send_timeout(combo, CB_GETCOUNT, WPARAM(0), LPARAM(0))
        .and_then(|v| usize::try_from(v.cast_signed()).ok())
        .unwrap_or(0)
        .min(MAX_FILTERS);
    let cur = send_timeout(combo, CB_GETCURSEL, WPARAM(0), LPARAM(0))
        .and_then(|v| u32::try_from(v.cast_signed()).ok())
        .map_or(1, |ix| ix.saturating_add(1));
    let mut out = Vec::with_capacity(count);
    for ix in 0..count {
        let len = send_timeout(combo, CB_GETLBTEXTLEN, WPARAM(ix), LPARAM(0))
            .and_then(|v| usize::try_from(v.cast_signed()).ok())
            .unwrap_or(0);
        if len == 0 || len > 2048 {
            continue;
        }
        let mut buf = vec![0u16; len + 1];
        let copied = send_timeout(
            combo,
            CB_GETLBTEXT,
            WPARAM(ix),
            LPARAM(buf.as_mut_ptr() as isize),
        )
        .and_then(|v| usize::try_from(v.cast_signed()).ok())
        .unwrap_or(0);
        if copied > 0 && copied <= len {
            let label = String::from_utf16_lossy(&buf[..copied]);
            out.push(parse_legacy_filter_label(&label));
        }
    }
    (out, cur)
}

fn select_combo_item(dialog: HWND, combo: HWND, zero_based: u32) {
    let _ = send_timeout(combo, CB_SETCURSEL, WPARAM(zero_based as usize), LPARAM(0));
    let wparam = ((CBN_SELCHANGE as usize) << 16) | (IDC_FILTER_COMBO as usize & 0xFFFF);
    // SAFETY: Notifies the parent dialog that the filter combobox selection changed.
    let _ = unsafe {
        PostMessageW(
            Some(dialog),
            WM_COMMAND,
            WPARAM(wparam),
            LPARAM(combo.0 as isize),
        )
    };
}

fn post_dialog_button(dialog: HWND, control_id: i32) {
    let button = dlg_item(dialog, control_id).map_or(0, |h| h.0 as isize);
    // SAFETY: Posts a standard button click command (`IDOK` or `IDCANCEL`) to the dialog.
    let _ = unsafe {
        PostMessageW(
            Some(dialog),
            WM_COMMAND,
            WPARAM(control_id as usize),
            LPARAM(button),
        )
    };
}

fn process_info(hwnd: HWND) -> Option<(u32, String)> {
    let mut pid = 0u32;
    // SAFETY: `GetWindowThreadProcessId` writes the owner PID into `&raw mut pid`.
    let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
    if pid == 0 {
        return None;
    }
    // SAFETY: Opens the target process with minimal read-only query rights and closes it via
    // `windows::core::Owned`.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    // SAFETY: `handle` is a valid Win32 process handle just returned by `OpenProcess`.
    let owned = unsafe { windows::core::Owned::new(handle) };
    let mut buf = vec![0u16; 1024];
    let mut len = u32::try_from(buf.len()).ok()?;
    // SAFETY: `buf` is valid for `len` UTF-16 code units; `len` receives the written length.
    unsafe {
        QueryFullProcessImageNameW(
            *owned,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &raw mut len,
        )
    }
    .ok()?;
    let full = OsString::from_wide(&buf[..len as usize]);
    let name = Path::new(&full).file_name()?.to_string_lossy().into_owned();
    Some((pid, name))
}
