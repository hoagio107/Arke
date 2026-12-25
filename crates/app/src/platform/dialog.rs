// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Platform facade for replacing Windows' Open / Save file dialogs with Arke (`arke_dialog.dll`)
//! and managing ownership/foreground of the GPUI picker window.

// Registration of `arke_dialog.dll` under HKCU\Software\Classes\CLSID.
#[cfg(not(windows))]
pub(crate) use super::port::dialog::{
    describe_registration, dialog_log_path, dll_available, is_machine_enabled,
    launch_elevated_machine_toggle, register_machine, restore_default, startup_check, sync,
    unregister_machine, windows_apps_path,
};
#[cfg(windows)]
pub(crate) use super::windows::dialog_machine::{
    is_machine_enabled, launch_elevated_toggle as launch_elevated_machine_toggle,
    unregister_machine,
};
#[cfg(windows)]
pub(crate) use super::windows::dialog_reg::{
    describe_registration, dialog_log_path, handled_by_this_exe, restore_default, windows_apps_path,
};

/// Zlib-compressed `arke_dialog.dll` embedded by `build.rs` for release builds (empty in dev
/// builds without `ARKE_EMBED_DIALOG_DLL`, which fall back to the sibling DLL beside `arke.exe`).
#[cfg(windows)]
const EMBEDDED_DLL_Z: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/arke_dialog.dll.z"));

/// Zlib-compressed 32-bit WOW64 `arke_dialog_x86.dll` embedded by `build.rs` for x64 release
/// builds (empty when not supplied).
#[cfg(windows)]
const EMBEDDED_DLL_X86_Z: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/arke_dialog_x86.dll.z"));

/// Decompresses an embedded dialog DLL blob on a background thread when present.
#[cfg(windows)]
fn unpack_blob(blob: &[u8], label: &str) -> Option<Vec<u8>> {
    use std::io::Read as _;
    if blob.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    match flate2::read::ZlibDecoder::new(blob).read_to_end(&mut out) {
        Ok(_) if !out.is_empty() => Some(out),
        Ok(_) => None,
        Err(err) => {
            log::error!("dialog proxy: embedded {label} cannot be unpacked: {err}");
            None
        }
    }
}

/// Decompresses the embedded native `arke_dialog.dll` on a background thread when present.
#[cfg(windows)]
fn unpack_embedded_dll() -> Option<Vec<u8>> {
    unpack_blob(EMBEDDED_DLL_Z, "arke_dialog.dll")
}

/// Decompresses the embedded 32-bit `arke_dialog_x86.dll` when present.
#[cfg(windows)]
fn unpack_embedded_x86_dll() -> Option<Vec<u8>> {
    unpack_blob(EMBEDDED_DLL_X86_Z, "arke_dialog_x86.dll")
}

/// Whether `arke_dialog.dll` is available (embedded inside `arke.exe` or sitting next to it).
#[cfg(windows)]
pub(crate) fn dll_available() -> bool {
    !EMBEDDED_DLL_Z.is_empty() || super::windows::dialog_reg::dll_available()
}

/// Synchronizes Windows' per-user Open/Save COM registration (64-bit + optional 32-bit WOW64)
/// with `wanted`, preferring embedded DLLs over stale sibling files.
#[cfg(windows)]
pub(crate) fn sync(wanted: bool) -> std::io::Result<()> {
    let embedded = wanted.then(unpack_embedded_dll).flatten();
    let embedded_x86 = wanted.then(unpack_embedded_x86_dll).flatten();
    super::windows::dialog_reg::sync_with_embedded_all(
        wanted,
        embedded.as_deref(),
        embedded_x86.as_deref(),
    )
}

/// Startup health check: stages/updates embedded (or sibling) DLLs and heals COM registration.
#[cfg(windows)]
pub(crate) fn startup_check(wanted: bool) {
    let embedded = wanted.then(unpack_embedded_dll).flatten();
    let embedded_x86 = wanted.then(unpack_embedded_x86_dll).flatten();
    super::windows::dialog_reg::startup_check_with_embedded_all(
        wanted,
        embedded.as_deref(),
        embedded_x86.as_deref(),
    );
}

/// Registers machine-wide (`HKLM`) dialog proxy for elevated Administrator apps (must run elevated).
#[cfg(windows)]
pub(crate) fn register_machine() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let embedded = unpack_embedded_dll();
    let embedded_x86 = unpack_embedded_x86_dll();
    super::windows::dialog_machine::register_machine(
        &exe,
        embedded.as_deref(),
        embedded_x86.as_deref(),
    )
}

// Picker window ownership, topmost mirroring, monitor lookup, and foreground handoff.
#[cfg(not(windows))]
pub(crate) use super::port::dialog::{
    app_in_foreground, enable_window, hand_foreground, is_foreground, monitor_of_window,
    owner_is_topmost, raise_above_owner, set_owner, set_topmost, window_exists,
};
#[cfg(windows)]
pub(crate) use super::windows::dialog_window::{
    app_in_foreground, enable_window, hand_foreground, is_foreground, monitor_of_window,
    owner_is_topmost, raise_above_owner, set_owner, set_topmost, window_exists,
};

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn embedded_dll_unpacks_cleanly_when_present() {
        if EMBEDDED_DLL_Z.is_empty() {
            assert!(unpack_embedded_dll().is_none());
        } else {
            let bytes = unpack_embedded_dll().expect("embedded arke_dialog.dll should unpack");
            assert!(
                bytes.starts_with(b"MZ"),
                "expected PE header in embedded DLL"
            );
            assert!(dll_available());
        }
    }
}
