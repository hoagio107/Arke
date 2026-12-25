// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Native Windows virtual disk mounting (`.iso`, `.vhd`, `.vhdx`) via dynamically loaded
//! `virtdisk.dll` from `System32`.
//!
//! Mounting `.iso` images uses read-only permanent attach (`ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY |
//! ATTACH_VIRTUAL_DISK_FLAG_PERMANENT_LIFETIME`), which works for standard (non-Administrator)
//! users on Windows 10/11 — matching File Explorer's built-in "Mount" action. Ejecting the
//! mounted drive already works through [`super::eject`].

use std::ffi::{CStr, c_void};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use arke_core::path::verbatim;
use arke_core::wide;
use windows::Win32::Foundation::{FreeLibrary, HANDLE, HMODULE};
use windows::Win32::Storage::FileSystem::GetLogicalDrives;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{GUID, Owned, PCSTR, PCWSTR};

/// `VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT`: `{EC984AEC-A0F9-47e9-901F-71415A66345B}`.
const VENDOR_MICROSOFT: GUID = GUID::from_u128(0xec98_4aec_a0f9_47e9_901f_7141_5a66_345b);

const VIRTUAL_STORAGE_TYPE_DEVICE_ISO: u32 = 1;
const VIRTUAL_STORAGE_TYPE_DEVICE_VHD: u32 = 2;
const VIRTUAL_STORAGE_TYPE_DEVICE_VHDX: u32 = 3;

const VIRTUAL_DISK_ACCESS_ATTACH_RO: u32 = 0x0001_0000;
const VIRTUAL_DISK_ACCESS_ALL: u32 = 0x003f_0000;

const OPEN_VIRTUAL_DISK_FLAG_NONE: u32 = 0;
const ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY: u32 = 0x0000_0001;
const ATTACH_VIRTUAL_DISK_FLAG_PERMANENT_LIFETIME: u32 = 0x0000_0004;

const ERROR_SUCCESS: u32 = 0;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_PRIVILEGE_NOT_HELD: u32 = 1314;

#[repr(C)]
struct VirtualStorageType {
    device_id: u32,
    vendor_id: GUID,
}

type OpenVirtualDiskFn = unsafe extern "system" fn(
    virtual_storage_type: *const VirtualStorageType,
    path: PCWSTR,
    virtual_disk_access_mask: u32,
    flags: u32,
    parameters: *const c_void,
    handle: *mut HANDLE,
) -> u32;

type AttachVirtualDiskFn = unsafe extern "system" fn(
    virtual_disk_handle: HANDLE,
    security_descriptor: *const c_void,
    flags: u32,
    provider_specific_flags: u32,
    parameters: *const c_void,
    overlapped: *const c_void,
) -> u32;

struct LoadedModule(HMODULE);

impl Drop for LoadedModule {
    fn drop(&mut self) {
        // SAFETY: `self.0` was returned by `LoadLibraryExW`.
        let _ = unsafe { FreeLibrary(self.0) };
    }
}

/// Returns `true` if `path` has a Windows-mountable virtual disk extension (`.iso`, `.vhd`, `.vhdx`).
#[must_use]
pub fn is_mountable_image(path: &Path) -> bool {
    device_type_for_path(path).is_some()
}

fn device_type_for_path(path: &Path) -> Option<u32> {
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("iso") {
        Some(VIRTUAL_STORAGE_TYPE_DEVICE_ISO)
    } else if ext.eq_ignore_ascii_case("vhd") {
        Some(VIRTUAL_STORAGE_TYPE_DEVICE_VHD)
    } else if ext.eq_ignore_ascii_case("vhdx") {
        Some(VIRTUAL_STORAGE_TYPE_DEVICE_VHDX)
    } else {
        None
    }
}

/// Finds the first newly added drive letter root (e.g. `F:\`) between two `GetLogicalDrives` bitmasks.
#[must_use]
pub fn find_new_drive_letter(before: u32, after: u32) -> Option<PathBuf> {
    let added = after & !before;
    if added == 0 {
        return None;
    }
    let bit = added.trailing_zeros();
    if bit >= 26 {
        return None;
    }
    let letter = char::from(b'A' + bit as u8);
    Some(PathBuf::from(format!("{letter}:\\")))
}

/// Mounts an `.iso`, `.vhd`, or `.vhdx` image via `System32\virtdisk.dll` and returns the newly
/// assigned drive root (e.g. `F:\`) if Windows mounts a drive letter within 1.5 seconds.
///
/// Must be called off the UI thread.
pub fn mount_virtual_disk(path: &Path) -> io::Result<Option<PathBuf>> {
    debug_assert!(!arke_core::fs::is_ui_thread());
    let Some(device_id) = device_type_for_path(path) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsupported virtual disk format",
        ));
    };
    let lib_w = wide("virtdisk.dll");
    // SAFETY: `lib_w` is NUL-terminated; `LOAD_LIBRARY_SEARCH_SYSTEM32` prevents DLL hijacking.
    let module =
        unsafe { LoadLibraryExW(PCWSTR(lib_w.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .map_err(|e| io::Error::other(format!("virtdisk.dll unavailable: {e}")))?;
    let _lib = LoadedModule(module);

    // SAFETY: `OpenVirtualDisk` exported by `virtdisk.dll` matches `OpenVirtualDiskFn`'s ABI.
    let open_fn = unsafe { resolve_proc::<OpenVirtualDiskFn>(module, c"OpenVirtualDisk") }?;
    // SAFETY: `AttachVirtualDisk` exported by `virtdisk.dll` matches `AttachVirtualDiskFn`'s ABI.
    let attach_fn = unsafe { resolve_proc::<AttachVirtualDiskFn>(module, c"AttachVirtualDisk") }?;

    // SAFETY: `GetLogicalDrives` takes no arguments and returns a bitmask of drive letters.
    let before_drives = unsafe { GetLogicalDrives() };

    let storage_type = VirtualStorageType {
        device_id,
        vendor_id: VENDOR_MICROSOFT,
    };
    let effective = if path.as_os_str().len() >= 248 {
        std::borrow::Cow::Owned(verbatim(path))
    } else {
        std::borrow::Cow::Borrowed(path)
    };
    let path_w = wide(effective.as_ref());
    let iso = device_id == VIRTUAL_STORAGE_TYPE_DEVICE_ISO;

    if iso {
        attach_readonly(open_fn, attach_fn, &storage_type, &path_w)?;
    } else {
        match open_disk(open_fn, &storage_type, &path_w, VIRTUAL_DISK_ACCESS_ALL) {
            Ok(handle) => {
                let status = call_attach(
                    attach_fn,
                    *handle,
                    ATTACH_VIRTUAL_DISK_FLAG_PERMANENT_LIFETIME,
                );
                drop(handle);
                if status == ERROR_ACCESS_DENIED || status == ERROR_PRIVILEGE_NOT_HELD {
                    attach_readonly(open_fn, attach_fn, &storage_type, &path_w)?;
                } else if status != ERROR_SUCCESS {
                    return Err(io::Error::from_raw_os_error(status.cast_signed()));
                }
            }
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(c) if c == ERROR_ACCESS_DENIED.cast_signed() || c == ERROR_PRIVILEGE_NOT_HELD.cast_signed()
                ) =>
            {
                attach_readonly(open_fn, attach_fn, &storage_type, &path_w)?;
            }
            Err(err) => return Err(err),
        }
    }

    let deadline = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < deadline {
        // SAFETY: `GetLogicalDrives` takes no arguments.
        let after = unsafe { GetLogicalDrives() };
        if let Some(root) = find_new_drive_letter(before_drives, after) {
            return Ok(Some(root));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(None)
}

fn attach_readonly(
    open_fn: OpenVirtualDiskFn,
    attach_fn: AttachVirtualDiskFn,
    storage_type: &VirtualStorageType,
    path_w: &[u16],
) -> io::Result<()> {
    let handle = open_disk(open_fn, storage_type, path_w, VIRTUAL_DISK_ACCESS_ATTACH_RO)?;
    let status = call_attach(
        attach_fn,
        *handle,
        ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY | ATTACH_VIRTUAL_DISK_FLAG_PERMANENT_LIFETIME,
    );
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.cast_signed()));
    }
    Ok(())
}

fn call_attach(attach_fn: AttachVirtualDiskFn, handle: HANDLE, flags: u32) -> u32 {
    // SAFETY: `handle` is an open virtual disk handle from `OpenVirtualDisk`; null parameters
    // select default version-1 attach options.
    unsafe {
        attach_fn(
            handle,
            std::ptr::null(),
            flags,
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    }
}

fn open_disk(
    open_fn: OpenVirtualDiskFn,
    storage_type: &VirtualStorageType,
    path_w: &[u16],
    access: u32,
) -> io::Result<Owned<HANDLE>> {
    let mut handle = HANDLE::default();
    // SAFETY: `storage_type` and `path_w` (NUL-terminated) remain valid for the duration of the call.
    let status = unsafe {
        open_fn(
            storage_type,
            PCWSTR(path_w.as_ptr()),
            access,
            OPEN_VIRTUAL_DISK_FLAG_NONE,
            std::ptr::null(),
            &raw mut handle,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.cast_signed()));
    }
    // SAFETY: `OpenVirtualDisk` succeeded and returned an exclusively owned Win32 HANDLE.
    Ok(unsafe { Owned::new(handle) })
}

/// # Safety
/// `T` must be the exact Windows ABI function pointer type exported as `name` from `module`.
unsafe fn resolve_proc<T: Copy>(module: HMODULE, name: &CStr) -> io::Result<T> {
    // SAFETY: `module` is a loaded DLL handle and `name` is NUL-terminated.
    let proc = unsafe { GetProcAddress(module, PCSTR(name.as_ptr().cast())) }.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("missing export {name:?}"),
        )
    })?;
    // SAFETY: Caller guarantees `T` matches the exact Windows ABI function pointer signature.
    Ok(unsafe { std::mem::transmute_copy(&proc) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_mountable_virtual_disk_extensions() {
        assert!(is_mountable_image(Path::new(r"C:\Images\Win11.ISO")));
        assert!(is_mountable_image(Path::new(r"D:\VMs\disk.vhd")));
        assert!(is_mountable_image(Path::new(r"D:\VMs\disk.vhdx")));
        assert!(!is_mountable_image(Path::new(r"C:\Temp\archive.zip")));
        assert!(!is_mountable_image(Path::new(r"C:\Temp\notes.txt")));
    }

    #[test]
    fn detects_newly_added_drive_letter_from_bitmask() {
        let before = 0b0000_1100; // C, D
        let after = 0b0010_1100; // C, D, F
        assert_eq!(
            find_new_drive_letter(before, after),
            Some(PathBuf::from(r"F:\"))
        );
        assert_eq!(find_new_drive_letter(before, before), None);
    }
}
