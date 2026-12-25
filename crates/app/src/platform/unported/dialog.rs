// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Windows Open / Save dialog replacement stand-ins on non-Windows targets.

use std::path::PathBuf;

use crate::platform::types::WindowRef;

/// Whether the Windows dialog proxy DLL is bundled: never off Windows.
pub(crate) const fn dll_available() -> bool {
    false
}

/// Read-only registration summary for "Report a problem": none off Windows.
pub(crate) const fn describe_registration() -> Vec<String> {
    Vec::new()
}

/// Path to per-app dialog exclusion list: none off Windows.
pub(crate) const fn windows_apps_path() -> Option<PathBuf> {
    None
}

/// Path to `dialog.log`: none off Windows.
pub(crate) const fn dialog_log_path() -> Option<PathBuf> {
    None
}

/// Synchronizes COM dialog registration: no-op off Windows.
#[expect(clippy::unnecessary_wraps, reason = "the same signature as Windows'")]
pub(crate) fn sync(_wanted: bool) -> std::io::Result<()> {
    Ok(())
}

/// Startup health check for COM dialog registration: no-op off Windows.
pub(crate) fn startup_check(_wanted: bool) {}

/// Restores Windows' default dialog registration: no-op off Windows.
#[expect(clippy::unnecessary_wraps, reason = "the same signature as Windows'")]
pub(crate) fn restore_default() -> std::io::Result<()> {
    Ok(())
}

/// Whether machine-wide (`HKLM`) admin dialog registration is active: false off Windows.
pub(crate) const fn is_machine_enabled() -> bool {
    false
}

/// Registers machine-wide (`HKLM`) dialog proxy: no-op off Windows.
#[expect(clippy::unnecessary_wraps, reason = "the same signature as Windows'")]
pub(crate) fn register_machine() -> std::io::Result<()> {
    Ok(())
}

/// Unregisters machine-wide (`HKLM`) dialog proxy: no-op off Windows.
#[expect(clippy::unnecessary_wraps, reason = "the same signature as Windows'")]
pub(crate) fn unregister_machine() -> std::io::Result<()> {
    Ok(())
}

/// Launches elevated helper to toggle machine-wide (`HKLM`) registration: no-op off Windows.
#[expect(clippy::unnecessary_wraps, reason = "the same signature as Windows'")]
pub(crate) fn launch_elevated_machine_toggle(_enable: bool) -> std::io::Result<()> {
    Ok(())
}

/// Sets a picker window's native owner: no-op off Windows.
pub(crate) fn set_owner(_window: WindowRef, _owner: isize) {}

/// Whether the owner window is always on top: false off Windows.
pub(crate) const fn owner_is_topmost(_owner: isize) -> bool {
    false
}

/// Sets or clears always-on-top on a picker window: no-op off Windows.
pub(crate) fn set_topmost(_window: WindowRef, _topmost: bool) {}

/// Whether a native owner window handle still exists: false off Windows.
pub(crate) const fn window_exists(_hwnd: isize) -> bool {
    false
}

/// Re-enables a native owner window: no-op off Windows.
pub(crate) fn enable_window(_hwnd: isize) {}

/// Hands foreground focus back to the owner window: false off Windows.
pub(crate) const fn hand_foreground(_owner: isize) -> bool {
    false
}

/// Monitor id of a native owner window: none off Windows.
pub(crate) const fn monitor_of_window(_hwnd: isize) -> Option<u64> {
    None
}

/// Raises the picker window above its owner: no-op off Windows.
pub(crate) fn raise_above_owner(_window: WindowRef) {}

/// Whether the picker window is currently foreground: false off Windows.
pub(crate) const fn is_foreground(_window: WindowRef) -> bool {
    false
}

/// Whether any window of this app is foreground: false off Windows.
pub(crate) const fn app_in_foreground() -> bool {
    false
}
