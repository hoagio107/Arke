//! Lock-free, zero-allocation `WH_KEYBOARD_LL` hook thread.
//!
//! Design invariant (verified by [`tests::hook_callback_is_lock_free_and_alloc_free`]):
//! The code between `HOOK_CALLBACK_START` and `HOOK_CALLBACK_END` NEVER touches any mutex/lock,
//! NEVER allocates on the heap (`Vec`, `String`, `format!`, `Box`), NEVER logs, and NEVER touches
//! COM. It reads atomic flags, advances a stack/atomic [`WinKeyMachine`], writes one byte into a
//! fixed-size atomic SPSC ring buffer, and calls `CallNextHookEx`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

use crate::keys::machine::ShellShortcut;
#[cfg(windows)]
use crate::keys::machine::{KeyDecision, MASK_VK, WinKeyMachine};

const RING_CAP: usize = 64;
const RING_MASK: usize = RING_CAP - 1;
/// If the UI thread stops pumping the heartbeat for more than 1.5 s, disable interception safely.
const HEARTBEAT_STALE_MS: u64 = 1_500;

/// Fixed-capacity lock-free SPSC ring buffer for [`ShellShortcut`] bytes.
struct ShortcutRing {
    slots: [AtomicU8; RING_CAP],
    head: AtomicUsize,
    tail: AtomicUsize,
}

impl ShortcutRing {
    const fn new() -> Self {
        #[expect(
            clippy::declare_interior_mutable_const,
            reason = "array initialization of fixed-size atomic slots"
        )]
        const ZERO: AtomicU8 = AtomicU8::new(0);
        Self {
            slots: [ZERO; RING_CAP],
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    #[cfg(windows)]
    fn push(&self, code: u8) {
        let head = self.head.load(Ordering::Relaxed);
        let next = (head + 1) & RING_MASK;
        if next == self.tail.load(Ordering::Acquire) {
            return; // Full -> drop silently rather than blocking keyboard input!
        }
        self.slots[head].store(code, Ordering::Relaxed);
        self.head.store(next, Ordering::Release);
    }

    fn pop(&self) -> Option<ShellShortcut> {
        let tail = self.tail.load(Ordering::Relaxed);
        if tail == self.head.load(Ordering::Acquire) {
            return None;
        }
        let code = self.slots[tail].load(Ordering::Relaxed);
        self.tail.store((tail + 1) & RING_MASK, Ordering::Release);
        ShellShortcut::from_u8(code)
    }
}

static SHELL_MODE_FLAG: AtomicBool = AtomicBool::new(false);
static INTERCEPT_WIN_FLAG: AtomicBool = AtomicBool::new(false);
static HEARTBEAT_MS: AtomicU64 = AtomicU64::new(0);
static RING: ShortcutRing = ShortcutRing::new();

#[cfg(windows)]
static START_EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

#[cfg(windows)]
fn monotonic_ms() -> u64 {
    let base = START_EPOCH.get_or_init(Instant::now);
    u64::try_from(base.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(not(windows))]
const fn monotonic_ms() -> u64 {
    0
}

// === HOOK_CALLBACK_START ===
#[cfg(windows)]
unsafe extern "system" fn ll_keyboard_proc(
    code: i32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use std::cell::Cell;

    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, KBDLLHOOKSTRUCT, LLKHF_INJECTED, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN,
        WM_SYSKEYUP,
    };

    thread_local! {
        static MACHINE: Cell<WinKeyMachine> = const { Cell::new(WinKeyMachine::new()) };
    }

    if code >= 0 && lparam.0 != 0 {
        // SAFETY: `code >= 0` guarantees Windows passed a valid `KBDLLHOOKSTRUCT` pointer.
        let info = unsafe { *(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let msg = u32::try_from(wparam.0).unwrap_or(0);
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

        if is_down || is_up {
            let now = monotonic_ms();
            let last_beat = HEARTBEAT_MS.load(Ordering::Relaxed);
            let alive = now.saturating_sub(last_beat) <= HEARTBEAT_STALE_MS;
            let shell_mode = alive && SHELL_MODE_FLAG.load(Ordering::Relaxed);
            let intercept_win = alive && INTERCEPT_WIN_FLAG.load(Ordering::Relaxed);
            let injected = (info.flags.0 & LLKHF_INJECTED.0) != 0;

            let decision = MACHINE.with(|cell| {
                let mut m = cell.get();
                let d = m.on_key(info.vkCode, is_down, injected, shell_mode, intercept_win);
                cell.set(m);
                d
            });

            match decision {
                KeyDecision::Pass => {}
                KeyDecision::SwallowAndAct(shortcut) => {
                    RING.push(shortcut as u8);
                    return windows::Win32::Foundation::LRESULT(1);
                }
                KeyDecision::MaskWinAndToggleLauncher => {
                    // Emit one unassigned key-up to suppress Explorer's Start menu cleanly.
                    let input = [INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(MASK_VK),
                                wScan: 0,
                                dwFlags: KEYEVENTF_KEYUP,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    }];
                    let cb = i32::try_from(size_of::<INPUT>()).unwrap_or(0);
                    // SAFETY: `input` is a valid single-element `INPUT` slice with matching size.
                    let _ = unsafe { SendInput(&input, cb) };
                    RING.push(ShellShortcut::ToggleLauncher as u8);
                }
            }
        }
    }

    // SAFETY: forwarding to the next hook in the chain as required by `WH_KEYBOARD_LL`.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
// === HOOK_CALLBACK_END ===

/// Handle owning the background `WH_KEYBOARD_LL` hook thread and UI shortcut channel.
pub(crate) struct KeyboardHook {
    stop: Arc<AtomicBool>,
    #[cfg(windows)]
    thread_id: Arc<std::sync::atomic::AtomicU32>,
    rx: flume::Receiver<ShellShortcut>,
}

impl KeyboardHook {
    /// Starts the low-level keyboard hook thread and shortcut relay.
    #[must_use]
    pub(crate) fn start(shell_mode: bool, intercept_win_tap: bool) -> Self {
        SHELL_MODE_FLAG.store(shell_mode, Ordering::Release);
        INTERCEPT_WIN_FLAG.store(intercept_win_tap, Ordering::Release);
        HEARTBEAT_MS.store(monotonic_ms(), Ordering::Release);

        let (tx, rx) = flume::bounded(32);
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(windows)]
        let thread_id = Arc::new(std::sync::atomic::AtomicU32::new(0));

        // Relay thread draining the lock-free ring buffer into `flume` (so the hook callback
        // itself never touches any channel lock or allocator).
        let stop_relay = Arc::clone(&stop);
        arke_platform::spawn_thread("shell-keys-relay", move || {
            while !stop_relay.load(Ordering::Acquire) {
                while let Some(shortcut) = RING.pop() {
                    let _ = tx.try_send(shortcut);
                }
                std::thread::sleep(Duration::from_millis(16));
            }
        });

        #[cfg(windows)]
        {
            let stop_hook = Arc::clone(&stop);
            let tid_slot = Arc::clone(&thread_id);
            arke_platform::spawn_thread("shell-keys-hook", move || {
                run_win32_hook_loop(&stop_hook, &tid_slot);
            });
            Self {
                stop,
                thread_id,
                rx,
            }
        }
        #[cfg(not(windows))]
        {
            Self { stop, rx }
        }
    }

    /// Updates live interception settings without restarting the hook thread.
    pub(crate) fn update_flags(&self, shell_mode: bool, intercept_win_tap: bool) {
        let _ = &self.stop;
        SHELL_MODE_FLAG.store(shell_mode, Ordering::Release);
        INTERCEPT_WIN_FLAG.store(intercept_win_tap, Ordering::Release);
    }

    /// Refreshes the UI liveness heartbeat (called every ~250 ms on the UI thread).
    pub(crate) fn heartbeat(&self) {
        let _ = &self.stop;
        HEARTBEAT_MS.store(monotonic_ms(), Ordering::Relaxed);
    }

    /// Async receiver yielding decoded [`ShellShortcut`] actions.
    #[must_use]
    pub(crate) const fn receiver(&self) -> &flume::Receiver<ShellShortcut> {
        &self.rx
    }
}

impl Drop for KeyboardHook {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        INTERCEPT_WIN_FLAG.store(false, Ordering::Release);
        SHELL_MODE_FLAG.store(false, Ordering::Release);
        #[cfg(windows)]
        {
            let tid = self.thread_id.load(Ordering::Acquire);
            if tid != 0 {
                // SAFETY: `PostThreadMessageW(WM_QUIT)` cleanly wakes the hook thread's `GetMessageW`.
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

#[cfg(windows)]
fn run_win32_hook_loop(stop: &AtomicBool, tid_slot: &std::sync::atomic::AtomicU32) {
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetMessageW, MSG, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    };

    // SAFETY: returns current OS thread identifier.
    let tid = unsafe { GetCurrentThreadId() };
    tid_slot.store(tid, Ordering::Release);

    // SAFETY: `ll_keyboard_proc` is `extern "system"`, lock-free, allocation-free, and never panics.
    let Ok(hook) = (unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0) })
    else {
        return;
    };

    let mut msg = MSG::default();
    while !stop.load(Ordering::Acquire) {
        // SAFETY: `msg` is a valid writable `MSG` struct on this thread's stack.
        let res = unsafe { GetMessageW(&raw mut msg, None, 0, 0) };
        if res.0 <= 0 {
            break;
        }
    }

    // SAFETY: `hook` was installed on this thread above and is unhooked once on exit.
    let _ = unsafe { UnhookWindowsHookEx(hook) };
}

#[cfg(test)]
mod tests {
    /// Source-scan invariant test inspired by RustyFiles' `shell-keys` rule: the low-level
    /// keyboard hook callback MUST stay strictly lock-free, allocation-free, log-free, and
    /// COM-free so Windows never silently unhooks us during input spikes.
    #[test]
    fn hook_callback_is_lock_free_and_alloc_free() {
        let src = include_str!("hook.rs");
        let start = src
            .find("// === HOOK_CALLBACK_START ===")
            .expect("missing hook callback start marker");
        let end = src
            .find("// === HOOK_CALLBACK_END ===")
            .expect("missing hook callback end marker");
        assert!(end > start);
        let body = &src[start..end];
        for forbidden in [
            "Mutex",
            "RwLock",
            ".lock(",
            "Vec",
            "String",
            "format!",
            "Box::new",
            "log::",
            "CoInitialize",
            "flume",
        ] {
            assert!(
                !body.contains(forbidden),
                "forbidden token `{forbidden}` found inside WH_KEYBOARD_LL callback"
            );
        }
    }
}
