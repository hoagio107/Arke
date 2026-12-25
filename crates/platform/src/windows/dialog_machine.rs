// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Opt-in machine-wide (`HKLM`) COM registration for `arke_dialog.dll` so elevated (Administrator)
//! applications also use Arke's Open / Save dialogs.
//!
//! Windows intentionally ignores per-user `HKCU\Software\Classes\CLSID` registrations inside
//! elevated processes (UAC security boundary). Registering under `HKLM\SOFTWARE\Classes\CLSID`
//! (and `WOW6432Node` for 32-bit elevated apps) requires administrator permission once via UAC
//! (`run_elevated` launching `arke.exe --register-dialogs-machine`).
//!
//! Safety guarantees:
//! - Every access is double-locked strictly to the two file-dialog CLSIDs under
//!   `SOFTWARE\Classes\CLSID` and `SOFTWARE\Classes\WOW6432Node\CLSID` (via [`ScopedMachineRegistry`]
//!   wrapping [`super::registry::MachineRegistry`]).
//! - Original `HKLM` values (including exact `REG_EXPAND_SZ` type and `ThreadingModel`) are backed
//!   up to `%ProgramData%\Arke\dialog\hklm-backup.json` before overwriting, and **restored** on
//!   unregister (falling back to Windows' built-in `REG_EXPAND_SZ %SystemRoot%\System32\comdlg32.dll`
//!   + `Apartment`). The `HKLM` `InprocServer32` keys are NEVER deleted.
//! - DLLs are staged into `%ProgramData%\Arke\dialog\` (readable by all elevated processes,
//!   writable only by administrators).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use arke_core::folder_handler::{Error as RegError, RegValue, Registry};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{ERROR_SUCCESS, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT,
    SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
};
use windows::core::{BOOL, HSTRING, Owned};

use super::dialog_reg::{self, CLASSES, CLASSES_WOW64, SIDECAR_NAME, SOURCE_SIDECAR_NAME};

/// Only these exact HKLM subtrees may ever be touched by [`ScopedMachineRegistry`].
const ALLOWED_PREFIXES: [&str; 4] = [
    r"Software\Classes\CLSID\{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}",
    r"Software\Classes\CLSID\{C0B4E2F3-BA21-4773-8DBA-335EC946EB8B}",
    r"Software\Classes\WOW6432Node\CLSID\{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}",
    r"Software\Classes\WOW6432Node\CLSID\{C0B4E2F3-BA21-4773-8DBA-335EC946EB8B}",
];

/// Windows' built-in `REG_EXPAND_SZ` default for `CLSID_FileOpenDialog` & `CLSID_FileSaveDialog`.
const WINDOWS_DEFAULT_COMDLG: &str = r"%SystemRoot%\System32\comdlg32.dll";
const REG_EXPAND_SZ_KIND: u32 = 2;
const BACKUP_FILE_NAME: &str = "hklm-backup.json";

fn allowed_key(key: &str) -> Result<(), RegError> {
    if key.contains("..") {
        return Err(RegError::Outside(format!(
            "refused HKLM key with traversal: {key}"
        )));
    }
    let ok = ALLOWED_PREFIXES.iter().any(|prefix| {
        key.len() >= prefix.len()
            && key.is_char_boundary(prefix.len())
            && key[..prefix.len()].eq_ignore_ascii_case(prefix)
            && (key.len() == prefix.len() || key.as_bytes()[prefix.len()] == b'\\')
    });
    if ok {
        Ok(())
    } else {
        Err(RegError::Outside(format!(
            "refused HKLM key outside dialog CLSIDs: {key}"
        )))
    }
}

/// Strictly scoped `HKEY_LOCAL_MACHINE` registry adapter for the two file-dialog CLSIDs only,
/// delegating Win32 I/O to [`super::registry::MachineRegistry`].
pub struct MachineRegistry;

impl Registry for MachineRegistry {
    fn key_exists(&self, key: &str) -> Result<bool, RegError> {
        allowed_key(key)?;
        super::registry::MachineRegistry.key_exists(key)
    }

    fn read(&self, key: &str, name: &str) -> Result<Option<RegValue>, RegError> {
        allowed_key(key)?;
        super::registry::MachineRegistry.read(key, name)
    }

    fn write(&self, key: &str, name: &str, value: &RegValue) -> Result<(), RegError> {
        allowed_key(key)?;
        super::registry::MachineRegistry.write(key, name, value)
    }

    fn delete_value(&self, key: &str, name: &str) -> Result<(), RegError> {
        allowed_key(key)?;
        super::registry::MachineRegistry.delete_value(key, name)
    }

    fn delete_key_if_empty(&self, key: &str) -> Result<bool, RegError> {
        allowed_key(key)?;
        super::registry::MachineRegistry.delete_key_if_empty(key)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SavedEntry {
    default_kind: u32,
    default_data: Vec<u8>,
    threading_model: Option<(u32, Vec<u8>)>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct HklmBackup {
    entries: BTreeMap<String, SavedEntry>,
}

fn decode_sz_or_expand(val: &RegValue) -> Option<String> {
    if (val.kind != 1 && val.kind != REG_EXPAND_SZ_KIND) || !val.data.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = val
        .data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16(&units[..end]).ok()
}

fn default_comdlg_value() -> RegValue {
    let mut data = Vec::with_capacity((WINDOWS_DEFAULT_COMDLG.len() + 1) * 2);
    for unit in WINDOWS_DEFAULT_COMDLG.encode_utf16().chain(Some(0u16)) {
        data.extend_from_slice(&unit.to_le_bytes());
    }
    RegValue {
        kind: REG_EXPAND_SZ_KIND,
        data,
    }
}

fn load_backup(path: &Path) -> HklmBackup {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_backup(path: &Path, backup: &HklmBackup) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json =
        serde_json::to_string_pretty(backup).map_err(|e| std::io::Error::other(e.to_string()))?;
    std::fs::write(path, json)
}

fn backup_prior_values(reg: &dyn Registry, classes_root: &str, backup: &mut HklmBackup) {
    for key in dialog_reg::server_keys(classes_root) {
        if backup.entries.contains_key(&key) {
            continue;
        }
        let Ok(Some(val)) = reg.read(&key, "") else {
            continue;
        };
        // Never overwrite a valid backup with Arke's own DLL path.
        if decode_sz_or_expand(&val).is_some_and(|s| dialog_reg::is_ours_path(&s)) {
            continue;
        }
        let threading = reg
            .read(&key, "ThreadingModel")
            .ok()
            .flatten()
            .map(|tm| (tm.kind, tm.data));
        backup.entries.insert(
            key,
            SavedEntry {
                default_kind: val.kind,
                default_data: val.data,
                threading_model: threading,
            },
        );
    }
}

fn restore_in(reg: &dyn Registry, classes_root: &str, backup: &HklmBackup) -> std::io::Result<()> {
    let fallback_dll = default_comdlg_value();
    let fallback_tm = RegValue::sz("Apartment");
    for key in dialog_reg::server_keys(classes_root) {
        let points_to_arke = reg
            .read(&key, "")
            .ok()
            .flatten()
            .and_then(|v| v.as_sz())
            .is_some_and(|s| dialog_reg::is_ours_path(&s));
        if !points_to_arke {
            continue;
        }
        if let Some(saved) = backup.entries.get(&key) {
            let val = RegValue {
                kind: saved.default_kind,
                data: saved.default_data.clone(),
            };
            reg.write(&key, "", &val)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            if let Some((tm_kind, tm_data)) = &saved.threading_model {
                let tm = RegValue {
                    kind: *tm_kind,
                    data: tm_data.clone(),
                };
                reg.write(&key, "ThreadingModel", &tm)
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
            } else {
                reg.write(&key, "ThreadingModel", &fallback_tm)
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
            }
        } else {
            // Restore Windows' built-in comdlg32.dll registration — NEVER delete HKLM CLSID keys!
            reg.write(&key, "", &fallback_dll)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            reg.write(&key, "ThreadingModel", &fallback_tm)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
        }
    }
    Ok(())
}

/// Protected SDDL for `%ProgramData%\Arke` and `%ProgramData%\Arke\dialog`:
/// Owner = Built-in Administrators, Protected DACL (no inherited `CREATOR OWNER` ACE),
/// Full Control for SYSTEM and Built-in Administrators, Read & Execute only for Built-in Users.
const ADMIN_STAGE_SDDL: &str = "O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;BU)";

/// Rejects reparse points / junctions and enforces an admin-only write DACL on `dir` so a
/// standard user cannot pre-create or tamper with `%ProgramData%\Arke\dialog`.
fn ensure_admin_only_dir(dir: &Path) -> std::io::Result<()> {
    let existed = dir.exists();
    if existed {
        let wide = HSTRING::from(dir.as_os_str());
        // SAFETY: `wide` is a NUL-terminated UTF-16 path string.
        let attrs = unsafe { GetFileAttributesW(&wide) };
        if attrs == INVALID_FILE_ATTRIBUTES || (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing reparse point or unreadable dir {}", dir.display()),
            ));
        }
    } else {
        std::fs::create_dir(dir)?;
    }
    let sddl = HSTRING::from(ADMIN_STAGE_SDDL);
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` is a NUL-terminated UTF-16 string; `sd` is freed via `Owned` below.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &sddl,
            SDDL_REVISION_1,
            &raw mut sd,
            None,
        )
    }
    .map_err(|e| std::io::Error::other(format!("parsing admin stage SDDL: {e}")))?;
    // SAFETY: `sd` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
    let _sd_guard = unsafe { Owned::new(HLOCAL(sd.0)) };

    let mut owner = PSID::default();
    let mut owner_defaulted = BOOL::default();
    // SAFETY: `sd` is valid for the duration of this function; out pointers are valid.
    unsafe { GetSecurityDescriptorOwner(sd, &raw mut owner, &raw mut owner_defaulted) }
        .map_err(|e| std::io::Error::other(format!("reading SDDL owner: {e}")))?;

    let mut dacl_present = BOOL::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut dacl_defaulted = BOOL::default();
    // SAFETY: `sd` is valid for the duration of this function; out pointers are valid.
    unsafe {
        GetSecurityDescriptorDacl(
            sd,
            &raw mut dacl_present,
            &raw mut dacl,
            &raw mut dacl_defaulted,
        )
    }
    .map_err(|e| std::io::Error::other(format!("reading SDDL DACL: {e}")))?;

    let target = HSTRING::from(dir.as_os_str());
    // SAFETY: `target`, `owner`, and `dacl` remain valid for the duration of the Win32 call.
    let status = unsafe {
        SetNamedSecurityInfoW(
            &target,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            Some(owner),
            None,
            Some(dacl),
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("securing {}: Win32 error {}", dir.display(), status.0),
        ));
    }
    Ok(())
}

/// Copies `exe` into the admin-protected `stage` directory atomically so elevated processes never
/// execute a user-writable `arke.exe` from `%LOCALAPPDATA%`.
fn stage_admin_exe(exe: &Path, stage: &Path) -> std::io::Result<PathBuf> {
    let bytes = std::fs::read(exe)?;
    let dst = stage.join("arke.exe");
    if !dialog_reg::same_bytes(&bytes, &dst) {
        let tag = dialog_reg::unique_stage_stamp();
        let tmp = stage.join(format!("arke.new.{tag}.exe"));
        std::fs::write(&tmp, &bytes)?;
        if dst.exists() {
            let backup = stage.join(format!("arke.old.{tag}.exe"));
            let _ = std::fs::rename(&dst, &backup);
        }
        if let Err(err) = std::fs::rename(&tmp, &dst) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
    }
    // Sweep unlocked old exe copies left from previous upgrades.
    if let Ok(entries) = std::fs::read_dir(stage) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let text = name.to_string_lossy();
            if (text.starts_with("arke.old.") || text.starts_with("arke.new."))
                && text.ends_with(".exe")
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(dst)
}

/// Machine-wide staging directory (`%ProgramData%\Foldy\dialog`), readable by elevated apps and
/// writable only by administrators.
#[must_use]
pub fn machine_stage_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
    base.join("Foldy").join("dialog")
}

/// Whether `HKLM\SOFTWARE\Classes\CLSID` currently points both file dialogs at Arke.
/// Read-only; requires no administrator rights.
#[must_use]
pub fn is_machine_enabled() -> bool {
    dialog_reg::is_enabled_in(&MachineRegistry, CLASSES)
}

/// Whether the machine-wide (`HKLM`) dialog registration (64-bit or 32-bit WOW64) belongs to `exe`.
#[must_use]
pub fn handled_by_this_exe(exe: &Path) -> bool {
    dialog_reg::handled_by_this_exe_in(&MachineRegistry, CLASSES, exe)
        || dialog_reg::handled_by_this_exe_in(&MachineRegistry, CLASSES_WOW64, exe)
}

/// Stages Arke's dialog DLL(s) and an admin-protected copy of `arke.exe` into
/// `%ProgramData%\Arke\dialog`, locks its DACL to Administrators/SYSTEM, backs up existing `HKLM`
/// values, and registers Arke under `HKLM`. Must be called from an elevated process.
pub fn register_machine(
    exe: &Path,
    embedded_x64: Option<&[u8]>,
    embedded_x86: Option<&[u8]>,
) -> std::io::Result<()> {
    let stage = machine_stage_dir();
    if let Some(parent) = stage.parent() {
        ensure_admin_only_dir(parent)?;
    }
    ensure_admin_only_dir(&stage)?;
    // Remove any legacy executable sidecar so elevated apps never follow user-writable paths.
    let _ = std::fs::remove_file(stage.join(SIDECAR_NAME));

    let backup_path = stage.join(BACKUP_FILE_NAME);
    let mut backup = load_backup(&backup_path);
    backup_prior_values(&MachineRegistry, CLASSES, &mut backup);
    backup_prior_values(&MachineRegistry, CLASSES_WOW64, &mut backup);
    save_backup(&backup_path, &backup)?;

    // Copy `arke.exe` itself into the admin-protected staging folder so elevated processes only
    // ever launch an admin-owned binary (prevents medium-to-high UAC privilege escalation).
    let _ = stage_admin_exe(exe, &stage)?;
    let _ = std::fs::write(
        stage.join(SOURCE_SIDECAR_NAME),
        format!("{}\n", exe.display()),
    );

    let staged_x64 = match embedded_x64 {
        Some(bytes) => dialog_reg::stage_bytes_no_sidecar(bytes, &stage)?,
        None => dialog_reg::stage_dll_no_sidecar(exe, &stage)?,
    };
    dialog_reg::enable_in(&MachineRegistry, &staged_x64, CLASSES).map_err(|err| {
        if err.to_string().contains("error 5") {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Windows Resource Protection (TrustedInstaller) keeps HKLM file-dialog CLSIDs read-only",
            )
        } else {
            err
        }
    })?;
    if let Ok(staged_x86) = match embedded_x86 {
        Some(bytes) => dialog_reg::stage_x86_bytes_no_sidecar(bytes, &stage),
        None => dialog_reg::stage_x86_dll_no_sidecar(exe, &stage),
    } {
        let _ = dialog_reg::enable_in(&MachineRegistry, &staged_x86, CLASSES_WOW64);
    }
    Ok(())
}

/// Restores the original `HKLM` dialog registrations (64-bit and 32-bit WOW64) from backup (or
/// Windows' built-in `comdlg32.dll` `REG_EXPAND_SZ` defaults) without ever deleting the `HKLM`
/// system CLSID keys, and cleans up `%ProgramData%\Arke\dialog`.
/// Must be called from an elevated process (`arke.exe --unregister-dialogs-machine`).
pub fn unregister_machine() -> std::io::Result<()> {
    let stage = machine_stage_dir();
    let backup_path = stage.join(BACKUP_FILE_NAME);
    let backup = load_backup(&backup_path);
    restore_in(&MachineRegistry, CLASSES, &backup)?;
    restore_in(&MachineRegistry, CLASSES_WOW64, &backup)?;
    let _ = std::fs::remove_file(&backup_path);
    let _ = std::fs::remove_dir_all(&stage);
    Ok(())
}

/// Launches the running `arke.exe` elevated via UAC (`ShellExecuteExW("runas")` + wait) to
/// register or restore machine-wide (`HKLM`) dialog interception for Administrator applications.
/// Blocks until the elevated helper exits; call from a background thread.
pub fn launch_elevated_toggle(enable: bool) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let flag = if enable {
        "--register-dialogs-machine"
    } else {
        "--unregister-dialogs-machine"
    };
    match super::run_elevated(&exe, flag) {
        Ok(0) => Ok(()),
        Ok(code) => Err(std::io::Error::other(format!(
            "elevated dialog toggle exited with code {code}"
        ))),
        Err(err) => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            err.to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arke_core::folder_handler::MemoryRegistry;

    #[test]
    fn machine_registry_refuses_keys_outside_dialog_clsids_and_non_ascii_safe() {
        assert!(
            allowed_key(
                r"Software\Classes\CLSID\{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}\InprocServer32"
            )
            .is_ok()
        );
        assert!(
            allowed_key(
                r"Software\Classes\WOW6432Node\CLSID\{C0B4E2F3-BA21-4773-8DBA-335EC946EB8B}"
            )
            .is_ok()
        );
        assert!(
            allowed_key(r"Software\Classes\CLSID\{00000000-0000-0000-0000-000000000000}").is_err()
        );
        assert!(
            allowed_key(r"Software\Classes\CLSID\{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}\..\Other")
                .is_err()
        );
        // Multi-byte UTF-8 boundary spanning prefix length must not panic.
        let non_ascii = "é".repeat(40);
        assert!(allowed_key(&non_ascii).is_err());
    }

    #[test]
    fn hklm_backup_and_restore_preserves_expand_sz_comdlg32() {
        let reg = MemoryRegistry::default();
        let orig = default_comdlg_value();
        let tm = RegValue::sz("Apartment");
        for key in dialog_reg::server_keys(CLASSES) {
            reg.write(&key, "", &orig).unwrap();
            reg.write(&key, "ThreadingModel", &tm).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let dll = dir.path().join("arke_dialog.dll");
        std::fs::write(&dll, b"fake").unwrap();

        let mut backup = HklmBackup::default();
        backup_prior_values(&reg, CLASSES, &mut backup);
        assert_eq!(backup.entries.len(), 2);

        dialog_reg::enable_in(&reg, &dll, CLASSES).unwrap();
        assert!(dialog_reg::is_enabled_in(&reg, CLASSES));

        restore_in(&reg, CLASSES, &backup).unwrap();
        assert!(!dialog_reg::is_enabled_in(&reg, CLASSES));
        for key in dialog_reg::server_keys(CLASSES) {
            let val = reg.read(&key, "").unwrap().expect("HKLM key must remain");
            assert_eq!(val.kind, REG_EXPAND_SZ_KIND);
            assert_eq!(
                decode_sz_or_expand(&val).as_deref(),
                Some(WINDOWS_DEFAULT_COMDLG)
            );
            let model = reg
                .read(&key, "ThreadingModel")
                .unwrap()
                .expect("ThreadingModel");
            assert_eq!(model.as_sz().as_deref(), Some("Apartment"));
        }
    }
}
