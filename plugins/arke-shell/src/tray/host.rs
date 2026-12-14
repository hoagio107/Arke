//! Background Win32 message-window thread hosting the notification area (`WM_COPYDATA`
//! `SHELLTRAYDATA` -> `NIM_ADD`/`MODIFY`/`DELETE`/`SETVERSION`, `TaskbarCreated` broadcast in
//! `Shell` mode, off-UI-thread `HICON`->RGBA conversion, and `(owner_hwnd, owner_pid)`-verified
//! click dispatch).

use std::sync::Arc;
#[cfg(windows)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::host::ShellMode;
use crate::tray::model::TrayEvent;

#[cfg(windows)]
static ATTACH_SEQ: AtomicU64 = AtomicU64::new(1);
#[cfg(windows)]
static FRAME_SEQ: AtomicU64 = AtomicU64::new(1);

/// Live handle to the background notification-area host thread.
pub(crate) struct TrayHost {
    stop: Arc<AtomicBool>,
    #[cfg(windows)]
    thread_id: Arc<std::sync::atomic::AtomicU32>,
    rx: flume::Receiver<TrayEvent>,
}

impl TrayHost {
    /// Starts the notification-area host thread.
    ///
    /// In [`ShellMode::Shell`], registers the real `"Shell_TrayWnd"` class and broadcasts
    /// `"TaskbarCreated"` so running applications attach their tray icons to Arke.
    /// In [`ShellMode::Beside`], uses a private `"ArkeShellTrayHost"` class so Explorer's real
    /// `"Shell_TrayWnd"` is never shadowed.
    #[must_use]
    pub(crate) fn start(mode: ShellMode) -> Self {
        let (tx, rx) = flume::bounded(256);
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(windows)]
        {
            let thread_id = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let stop_bg = Arc::clone(&stop);
            let tid_bg = Arc::clone(&thread_id);
            let attach_seq = ATTACH_SEQ.fetch_add(1, Ordering::Relaxed);
            arke_platform::spawn_thread("shell-tray-host", move || {
                run_win32_tray_host(mode, attach_seq, tx, &stop_bg, &tid_bg);
            });
            Self {
                stop,
                thread_id,
                rx,
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (mode, tx);
            Self { stop, rx }
        }
    }

    /// Channel delivering decoded [`TrayEvent`] updates to the UI view.
    #[must_use]
    pub(crate) const fn receiver(&self) -> &flume::Receiver<TrayEvent> {
        &self.rx
    }
}

impl Drop for TrayHost {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(windows)]
        {
            let tid = self.thread_id.load(Ordering::Acquire);
            if tid != 0 {
                // SAFETY: wakes `GetMessageW` cleanly on the tray host thread.
                let _ = unsafe {
                    windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                        tid,
                        windows::Win32::UI::WindowsAndMessaging::WM_QUIT,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(0),
                    )
                };
            }
        }
    }
}

/// Checks whether `(owner_hwnd, owner_pid)` is still a live window belonging to `owner_pid`.
#[must_use]
pub(crate) fn is_owner_alive(owner_hwnd: isize, owner_pid: u32) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow};

        if owner_hwnd == 0 || owner_pid == 0 {
            return false;
        }
        let hwnd = HWND(owner_hwnd as *mut core::ffi::c_void);
        // SAFETY: `IsWindow` safely validates an arbitrary `HWND`.
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return false;
        }
        let mut live_pid = 0u32;
        // SAFETY: `hwnd` is valid and `live_pid` is a valid out-pointer.
        let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut live_pid)) };
        live_pid == owner_pid
    }
    #[cfg(not(windows))]
    {
        let _ = (owner_hwnd, owner_pid);
        false
    }
}

/// Forwards a left or right click to a tray icon owner ONLY after verifying `(owner_hwnd, owner_pid)`.
pub(crate) fn send_tray_click(
    owner_hwnd: isize,
    owner_pid: u32,
    uid: u32,
    callback_msg: u32,
    version: u32,
    right_click: bool,
) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            GetCursorPos, PostMessageW, SetForegroundWindow, WM_CONTEXTMENU, WM_LBUTTONUP,
            WM_RBUTTONUP,
        };

        if callback_msg == 0 || !is_owner_alive(owner_hwnd, owner_pid) {
            return;
        }
        let hwnd = HWND(owner_hwnd as *mut core::ffi::c_void);
        // SAFETY: `hwnd` was verified live and owned by `owner_pid`.
        let _ = unsafe { SetForegroundWindow(hwnd) };

        let mouse_msg = if right_click {
            WM_RBUTTONUP
        } else {
            WM_LBUTTONUP
        };

        if version >= 4 {
            let mut pt = POINT::default();
            // SAFETY: `pt` is a valid writable `POINT` on the stack.
            let _ = unsafe { GetCursorPos(&raw mut pt) };
            let xy = ((pt.y.cast_unsigned() & 0xFFFF) << 16) | (pt.x.cast_unsigned() & 0xFFFF);
            let lparam = ((u64::from(uid) & 0xFFFF) << 16) | (u64::from(mouse_msg) & 0xFFFF);
            // SAFETY: posting asynchronous notification message to verified live owner HWND.
            let _ = unsafe {
                PostMessageW(
                    Some(hwnd),
                    callback_msg,
                    WPARAM(usize::try_from(xy).unwrap_or(0)),
                    LPARAM(isize::try_from(lparam).unwrap_or(0)),
                )
            };
            if right_click {
                let ctx_lp =
                    ((u64::from(uid) & 0xFFFF) << 16) | (u64::from(WM_CONTEXTMENU) & 0xFFFF);
                // SAFETY: posting asynchronous `WM_CONTEXTMENU` notification for v4 tray protocol.
                let _ = unsafe {
                    PostMessageW(
                        Some(hwnd),
                        callback_msg,
                        WPARAM(usize::try_from(xy).unwrap_or(0)),
                        LPARAM(isize::try_from(ctx_lp).unwrap_or(0)),
                    )
                };
            }
        } else {
            // SAFETY: posting legacy v0/v3 notification message to verified live owner HWND.
            let _ = unsafe {
                PostMessageW(
                    Some(hwnd),
                    callback_msg,
                    WPARAM(uid as usize),
                    LPARAM(isize::try_from(mouse_msg).unwrap_or(0)),
                )
            };
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (
            owner_hwnd,
            owner_pid,
            uid,
            callback_msg,
            version,
            right_click,
        );
    }
}

#[cfg(windows)]
struct HostCtx {
    tx: flume::Sender<TrayEvent>,
    attach_seq: u64,
}

#[cfg(windows)]
fn run_win32_tray_host(
    mode: ShellMode,
    attach_seq: u64,
    tx: flume::Sender<TrayEvent>,
    stop: &AtomicBool,
    tid_slot: &std::sync::atomic::AtomicU32,
) {
    use windows::Win32::Foundation::{HINSTANCE, LPARAM, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_BROADCAST, MSG,
        PostMessageW, RegisterClassW, RegisterWindowMessageW, TranslateMessage, UnregisterClassW,
        WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
    };
    use windows::core::{PCWSTR, w};

    // SAFETY: returns current OS thread identifier.
    let tid = unsafe { GetCurrentThreadId() };
    tid_slot.store(tid, Ordering::Release);

    // SAFETY: passing `None` retrieves current executable module handle.
    let Ok(hmod) = (unsafe { GetModuleHandleW(None) }) else {
        return;
    };
    let hinst = HINSTANCE(hmod.0);

    let class_name = if mode == ShellMode::Shell {
        "Shell_TrayWnd"
    } else {
        "ArkeShellTrayHost"
    };
    let class_wide = arke_core::wide(class_name);

    let wc = WNDCLASSW {
        lpfnWndProc: Some(tray_wnd_proc),
        hInstance: hinst,
        lpszClassName: PCWSTR(class_wide.as_ptr()),
        ..Default::default()
    };
    // SAFETY: `wc` points to a valid `WNDCLASSW` with NUL-terminated class name.
    let _ = unsafe { RegisterClassW(&raw const wc) };

    let ctx = Box::new(HostCtx { tx, attach_seq });
    let ctx_ptr = Box::into_raw(ctx);

    // SAFETY: creates a hidden 0x0 message window owned by this thread; `ctx_ptr` is reclaimed
    // cleanly after `DestroyWindow` below.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            PCWSTR(class_wide.as_ptr()),
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst),
            Some(ctx_ptr.cast()),
        )
    };

    let Ok(hwnd) = hwnd else {
        // SAFETY: `CreateWindowExW` failed so `tray_wnd_proc` never retained `ctx_ptr`.
        let _ = unsafe { Box::from_raw(ctx_ptr) };
        return;
    };

    if mode == ShellMode::Shell {
        // Notify already-running apps that a `Shell_TrayWnd` host is ready so they re-add icons.
        // SAFETY: static NUL-terminated message name.
        let msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        if msg != 0 {
            // SAFETY: asynchronous broadcast to top-level windows.
            let _ = unsafe { PostMessageW(Some(HWND_BROADCAST), msg, WPARAM(0), LPARAM(0)) };
        }
    }

    let mut msg = MSG::default();
    while !stop.load(Ordering::Acquire) {
        // SAFETY: `msg` is a valid writable `MSG` struct on this thread's stack.
        let res = unsafe { GetMessageW(&raw mut msg, None, 0, 0) };
        if res.0 <= 0 {
            break;
        }
        // SAFETY: translating message retrieved by `GetMessageW`.
        let _ = unsafe { TranslateMessage(&raw const msg) };
        // SAFETY: dispatching message retrieved by `GetMessageW`.
        let _ = unsafe { DispatchMessageW(&raw const msg) };
    }

    // SAFETY: `hwnd` was created on this thread above.
    let _ = unsafe { DestroyWindow(hwnd) };
    // SAFETY: `hwnd` is destroyed so no further `tray_wnd_proc` calls can access `ctx_ptr`.
    let _ = unsafe { Box::from_raw(ctx_ptr) };
    // SAFETY: matching `RegisterClassW` above after all windows of the class are destroyed.
    let _ = unsafe { UnregisterClassW(PCWSTR(class_wide.as_ptr()), Some(hinst)) };
}

#[cfg(windows)]
unsafe extern "system" fn tray_wnd_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::System::DataExchange::COPYDATASTRUCT;
    use windows::Win32::UI::WindowsAndMessaging::{
        CREATESTRUCTW, DefWindowProcW, GWLP_USERDATA, GetWindowLongPtrW, SetWindowLongPtrW,
        WM_COPYDATA, WM_NCCREATE,
    };

    if msg == WM_NCCREATE && lparam.0 != 0 {
        // SAFETY: `WM_NCCREATE` passes a valid `CREATESTRUCTW` pointer in `lparam`.
        let cs = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        let user = cs.lpCreateParams as isize;
        // SAFETY: storing non-owning pointer to `HostCtx` for this window's lifetime.
        let _ = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, user) };
    }

    if msg == WM_COPYDATA && lparam.0 != 0 {
        // SAFETY: reading the `HostCtx` pointer stored in `WM_NCCREATE`.
        let user = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
        if user != 0 {
            // SAFETY: `HostCtx` outlives `hwnd` until `DestroyWindow` finishes.
            let ctx = unsafe { &*(user as *const HostCtx) };
            // SAFETY: `WM_COPYDATA` passes a valid `COPYDATASTRUCT` pointer in `lparam`.
            let cds = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
            if handle_copydata(ctx, cds) {
                return LRESULT(1);
            }
        }
    }

    // SAFETY: standard default window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Wire format header sent by `Shell_NotifyIconW` inside `WM_COPYDATA` (`dwData == 1`).
#[cfg(windows)]
#[repr(C)]
struct ShellTrayDataHeader {
    signature: u32,
    notify_message: u32,
}

#[cfg(windows)]
const SHELL_TRAY_SIGNATURE: u32 = 0x3475_3423;

/// Fixed 32-bit wire layout of `NOTIFYICONDATAW` passed over `WM_COPYDATA` (handles are 32-bit on
/// wire even on x64 Windows!).
#[cfg(windows)]
#[repr(C)]
struct WireNotifyIconDataW {
    cb_size: u32,
    hwnd: u32,
    uid: u32,
    flags: u32,
    callback_msg: u32,
    hicon: u32,
    tip: [u16; 128],
    state: u32,
    state_mask: u32,
    info: [u16; 256],
    timeout_or_version: u32,
    info_title: [u16; 64],
    info_flags: u32,
    guid: [u8; 16],
}

#[cfg(windows)]
fn handle_copydata(
    ctx: &HostCtx,
    cds: &windows::Win32::System::DataExchange::COPYDATASTRUCT,
) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::{
        NIF_GUID, NIF_ICON, NIF_MESSAGE, NIF_STATE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NIM_SETVERSION, NIS_HIDDEN,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, HICON};

    if cds.dwData != 1 || cds.lpData.is_null() {
        return false;
    }
    let header_sz = size_of::<ShellTrayDataHeader>();
    let min_payload = header_sz + 24; // minimum cbSize..hIcon
    if (cds.cbData as usize) < min_payload {
        return false;
    }

    // SAFETY: `cds.lpData` is readable for `cds.cbData` bytes, verified >= `header_sz`.
    let bytes =
        unsafe { core::slice::from_raw_parts(cds.lpData.cast::<u8>(), cds.cbData as usize) };
    let header = ShellTrayDataHeader {
        signature: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        notify_message: u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
    };
    if header.signature != SHELL_TRAY_SIGNATURE {
        return false;
    }

    let payload = &bytes[header_sz..];
    let mut wire_bytes = [0u8; size_of::<WireNotifyIconDataW>()];
    let copy_len = payload.len().min(wire_bytes.len());
    wire_bytes[..copy_len].copy_from_slice(&payload[..copy_len]);
    // SAFETY: `WireNotifyIconDataW` is a plain `#[repr(C)]` integer/byte struct; zero-padded copy
    // is valid for all bit patterns.
    let data: WireNotifyIconDataW =
        unsafe { core::ptr::read_unaligned(wire_bytes.as_ptr().cast()) };

    let owner_hwnd = data.hwnd.cast_signed() as isize;
    let mut owner_pid = 0u32;
    if owner_hwnd != 0 {
        let hwnd = HWND(owner_hwnd as *mut core::ffi::c_void);
        // SAFETY: `GetWindowThreadProcessId` safely validates `hwnd` and writes `owner_pid`.
        let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut owner_pid)) };
    }

    let guid = ((data.flags & NIF_GUID.0) != 0 && copy_len >= size_of::<WireNotifyIconDataW>())
        .then_some(data.guid);
    let id = crate::tray::model::stable_id(owner_hwnd, data.uid, guid);

    let event = match header.notify_message {
        x if x == NIM_ADD.0 || x == NIM_MODIFY.0 => {
            let callback_msg = ((data.flags & NIF_MESSAGE.0) != 0).then_some(data.callback_msg);
            let tooltip = ((data.flags & NIF_TIP.0) != 0).then(|| {
                let end = data
                    .tip
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(data.tip.len());
                String::from_utf16_lossy(&data.tip[..end])
            });
            let owner_hidden = ((data.flags & NIF_STATE.0) != 0
                && (data.state_mask & NIS_HIDDEN.0) != 0)
                .then_some((data.state & NIS_HIDDEN.0) != 0);
            let icon = if (data.flags & NIF_ICON.0) != 0 && data.hicon != 0 {
                let hicon = HICON(data.hicon as usize as *mut core::ffi::c_void);
                hicon_to_rgba(hicon, ctx.attach_seq)
            } else {
                None
            };
            TrayEvent::Upsert {
                id,
                owner_hwnd,
                owner_pid,
                uid: data.uid,
                callback_msg,
                tooltip,
                owner_hidden,
                icon,
            }
        }
        x if x == NIM_DELETE.0 => TrayEvent::Delete { id },
        x if x == NIM_SETVERSION.0 => TrayEvent::SetVersion {
            id,
            version: data.timeout_or_version,
        },
        _ => return false,
    };

    let _ = ctx.tx.try_send(event);
    true
}

/// Converts a Win32 `HICON` into a 24×24 RGBA [`TrayIconFrame`] off the UI thread.
#[cfg(windows)]
pub(crate) fn hicon_to_rgba(
    hicon: windows::Win32::UI::WindowsAndMessaging::HICON,
    attach_seq: u64,
) -> Option<crate::tray::model::TrayIconFrame> {
    hicon_to_rgba_sized(hicon, 24, attach_seq)
}

/// Converts a Win32 `HICON` into an `edge_px × edge_px` RGBA [`TrayIconFrame`] off the UI thread.
#[cfg(windows)]
pub(crate) fn hicon_to_rgba_sized(
    hicon: windows::Win32::UI::WindowsAndMessaging::HICON,
    edge_px: i32,
    attach_seq: u64,
) -> Option<crate::tray::model::TrayIconFrame> {
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, HGDIOBJ, SelectObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{DI_NORMAL, DrawIconEx};

    let icon_px = edge_px.clamp(16, 128);
    // SAFETY: creates an in-memory compatible DC for offscreen icon rendering.
    let hdc = unsafe { CreateCompatibleDC(None) };
    if hdc.is_invalid() {
        return None;
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(0),
            biWidth: icon_px,
            biHeight: -icon_px, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits_ptr: *mut core::ffi::c_void = core::ptr::null_mut();
    // SAFETY: `bmi` is initialized for an `icon_px` 32-bpp DIB section; `bits_ptr` is a valid out-ptr.
    let Ok(hbmp) = (unsafe {
        CreateDIBSection(
            Some(hdc),
            &raw const bmi,
            DIB_RGB_COLORS,
            &raw mut bits_ptr,
            None,
            0,
        )
    }) else {
        // SAFETY: `hdc` was created above.
        let _ = unsafe { DeleteDC(hdc) };
        return None;
    };

    if bits_ptr.is_null() {
        // SAFETY: cleaning up GDI bitmap created above.
        let _ = unsafe { DeleteObject(HGDIOBJ(hbmp.0)) };
        // SAFETY: cleaning up compatible DC created above.
        let _ = unsafe { DeleteDC(hdc) };
        return None;
    }

    // SAFETY: selecting `hbmp` into our private memory DC.
    let old = unsafe { SelectObject(hdc, HGDIOBJ(hbmp.0)) };
    let byte_len = (icon_px * icon_px * 4) as usize;
    // SAFETY: `bits_ptr` points to `byte_len` writable bytes backed by `hbmp`.
    unsafe { core::ptr::write_bytes(bits_ptr.cast::<u8>(), 0, byte_len) };

    // SAFETY: drawing `hicon` into our DIB section.
    let drawn =
        unsafe { DrawIconEx(hdc, 0, 0, hicon, icon_px, icon_px, 0, None, DI_NORMAL) }.is_ok();

    let mut rgba = vec![0u8; byte_len];
    if drawn {
        // SAFETY: `bits_ptr` remains valid while `hbmp` is alive.
        let src = unsafe { core::slice::from_raw_parts(bits_ptr.cast::<u8>(), byte_len) };
        // Convert BGRA -> RGBA and fix icons that leave alpha at 0 while writing non-zero RGB.
        let mut any_alpha = false;
        for (dst_px, src_px) in rgba
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(src.as_chunks::<4>().0)
        {
            dst_px[0] = src_px[2];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[0];
            dst_px[3] = src_px[3];
            if src_px[3] != 0 {
                any_alpha = true;
            }
        }
        if !any_alpha {
            for px in rgba.as_chunks_mut::<4>().0 {
                if px[0] != 0 || px[1] != 0 || px[2] != 0 {
                    px[3] = 255;
                }
            }
        }
    }

    // SAFETY: restoring prior GDI selection before deleting `hbmp`.
    let _ = unsafe { SelectObject(hdc, old) };
    // SAFETY: freeing `hbmp` created above.
    let _ = unsafe { DeleteObject(HGDIOBJ(hbmp.0)) };
    // SAFETY: freeing `hdc` created above.
    let _ = unsafe { DeleteDC(hdc) };

    if !drawn {
        return None;
    }
    let seq = FRAME_SEQ.fetch_add(1, Ordering::Relaxed);
    Some(crate::tray::model::TrayIconFrame {
        image_key: format!("tray-{attach_seq}-{seq}"),
        width: icon_px.cast_unsigned(),
        height: icon_px.cast_unsigned(),
        rgba,
    })
}
