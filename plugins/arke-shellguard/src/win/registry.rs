//! Per-user `HKCU\Software\Microsoft\Windows NT\CurrentVersion\Winlogon\Shell` registry helpers.
//!
//! Strictly scoped to `HKEY_CURRENT_USER` — never touches `HKEY_LOCAL_MACHINE`.

use std::io;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW,
    RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
};
use windows::core::{PCWSTR, w};

/// Registry subkey under `HKEY_CURRENT_USER` holding the per-user shell command.
pub const WINLOGON_SUBKEY: &str = r"Software\Microsoft\Windows NT\CurrentVersion\Winlogon";
/// Registry value name under [`WINLOGON_SUBKEY`].
pub const SHELL_VALUE_NAME: &str = "Shell";

fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// RAII wrapper for an open Win32 `HKEY`.
struct OwnedKey(HKEY);

impl Drop for OwnedKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an owned registry key handle opened by this module.
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }
}

/// Reads `HKCU\Software\Microsoft\Windows NT\CurrentVersion\Winlogon\Shell` if present.
#[must_use]
pub fn read_hkcu_shell() -> Option<String> {
    let subkey = to_wide_nul(WINLOGON_SUBKEY);
    let mut key = HKEY::default();
    // SAFETY: `subkey` is NUL-terminated and `key` is a valid out-pointer.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &raw mut key,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let key = OwnedKey(key);

    let mut bytes = 0u32;
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    // SAFETY: querying required byte length with null data buffer.
    let status = unsafe {
        RegGetValueW(
            key.0,
            None,
            w!("Shell"),
            flags,
            None,
            None,
            Some(&raw mut bytes),
        )
    };
    if status != ERROR_SUCCESS || bytes == 0 || bytes > 32 * 1024 {
        return None;
    }

    let u16_len = (bytes as usize).div_ceil(2);
    let mut buf = vec![0u16; u16_len];
    let mut out_bytes = u32::try_from(buf.len() * 2).unwrap_or(u32::MAX);
    // SAFETY: `buf` is writable for `out_bytes` bytes; `key.0` is open for query.
    let status = unsafe {
        RegGetValueW(
            key.0,
            None,
            w!("Shell"),
            flags,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&raw mut out_bytes),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let count = (out_bytes as usize / 2).min(buf.len());
    let slice = &buf[..count];
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    let value = String::from_utf16_lossy(&slice[..end]);
    (!value.trim().is_empty()).then_some(value)
}

/// Writes `HKCU\Software\Microsoft\Windows NT\CurrentVersion\Winlogon\Shell` as `REG_SZ`.
pub fn set_hkcu_shell(command: &str) -> io::Result<()> {
    let subkey = to_wide_nul(WINLOGON_SUBKEY);
    let mut key = HKEY::default();
    // SAFETY: `subkey` is NUL-terminated and `key` is a valid out-pointer.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &raw mut key,
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.0.cast_signed()));
    }
    let key = OwnedKey(key);
    let wide = to_wide_nul(command);
    let byte_len = wide.len() * 2;
    let mut raw = Vec::with_capacity(byte_len);
    for unit in wide {
        raw.extend_from_slice(&unit.to_le_bytes());
    }
    // SAFETY: `key.0` is open for write and `raw` holds NUL-terminated UTF-16 bytes.
    let status = unsafe { RegSetValueExW(key.0, w!("Shell"), Some(0), REG_SZ, Some(&raw)) };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.0.cast_signed()));
    }
    Ok(())
}

/// Removes `HKCU\Software\Microsoft\Windows NT\CurrentVersion\Winlogon\Shell` so the next sign-in
/// uses the system default Windows Explorer shell.
pub fn clear_hkcu_shell() -> io::Result<()> {
    let subkey = to_wide_nul(WINLOGON_SUBKEY);
    let mut key = HKEY::default();
    // SAFETY: `subkey` is NUL-terminated and `key` is a valid out-pointer.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_SET_VALUE,
            &raw mut key,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status.0.cast_signed()));
    }
    let key = OwnedKey(key);
    // SAFETY: `key.0` is open for write and value name is static NUL-terminated UTF-16.
    let status = unsafe { RegDeleteValueW(key.0, w!("Shell")) };
    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status.0.cast_signed()))
    }
}
