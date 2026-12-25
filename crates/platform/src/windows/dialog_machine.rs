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

use super::dialog_reg::{self, CLASSES, CLASSES_WOW64};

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

/// Machine-wide staging directory (`%ProgramData%\Arke\dialog`), readable by elevated apps.
#[must_use]
pub fn machine_stage_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
    base.join("Arke").join("dialog")
}

/// Whether `HKLM\SOFTWARE\Classes\CLSID` currently points both file dialogs at Arke.
/// Read-only; requires no administrator rights.
#[must_use]
pub fn is_machine_enabled() -> bool {
    dialog_reg::is_enabled_in(&MachineRegistry, CLASSES)
}

/// Stages Arke's dialog DLL(s) into `%ProgramData%\Arke\dialog`, backs up existing `HKLM` values,
/// and registers Arke under `HKLM`. Must be called from an elevated process.
pub fn register_machine(
    exe: &Path,
    embedded_x64: Option<&[u8]>,
    embedded_x86: Option<&[u8]>,
) -> std::io::Result<()> {
    let stage = machine_stage_dir();
    let backup_path = stage.join(BACKUP_FILE_NAME);
    let mut backup = load_backup(&backup_path);
    backup_prior_values(&MachineRegistry, CLASSES, &mut backup);
    backup_prior_values(&MachineRegistry, CLASSES_WOW64, &mut backup);
    save_backup(&backup_path, &backup)?;

    let staged_x64 = match embedded_x64 {
        Some(bytes) => dialog_reg::stage_bytes(bytes, exe, &stage)?,
        None => dialog_reg::stage_dll(exe, &stage)?,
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
        Some(bytes) => dialog_reg::stage_x86_bytes(bytes, exe, &stage),
        None => dialog_reg::stage_x86_dll(exe, &stage),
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
