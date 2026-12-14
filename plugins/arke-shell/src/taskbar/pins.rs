//! Imports the user's existing Windows taskbar pins on first launch (inspired directly by
//! RustyFiles' `rf-win/src/dock/pins.rs`), reading `%APPDATA%\Microsoft\Internet Explorer\Quick
//! Launch\User Pinned\TaskBar\*.lnk` in the order recorded in
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Taskband\Favorites`.

use std::collections::BTreeSet;
#[cfg(windows)]
use std::path::PathBuf;

use crate::config::PinnedApp;
use crate::taskbar::model::normalize_app_key;

/// Parsed UTF-16 text runs from a single Windows `Taskband\Favorites` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TaskbandRecord {
    /// Printable UTF-16 runs inside the record's PIDL bytes.
    pub(crate) texts: Vec<String>,
}

/// Parses Windows 11's `Taskband\Favorites` binary blob (`0x00` + LE `u32` len + bytes, ended by
/// `0xFF`) into ordered [`TaskbandRecord`]s.
#[must_use]
pub(crate) fn parse_taskband_favorites(blob: &[u8]) -> Vec<TaskbandRecord> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < blob.len() {
        if blob[pos] != 0x00 {
            break;
        }
        let Some(len_bytes) = blob.get(pos + 1..pos + 5) else {
            break;
        };
        let len =
            u32::from_le_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]]) as usize;
        let Some(rec) = blob.get(pos + 5..pos + 5 + len) else {
            break;
        };
        out.push(TaskbandRecord {
            texts: extract_utf16_runs(rec, 4),
        });
        pos += 5 + len;
    }
    out
}

fn extract_utf16_runs(bytes: &[u8], min_chars: usize) -> Vec<String> {
    let mut runs = Vec::new();
    for align in 0..2 {
        let mut cur: Vec<u16> = Vec::new();
        let mut i = align;
        while i + 1 < bytes.len() {
            let unit = u16::from_le_bytes([bytes[i], bytes[i + 1]]);
            if unit >= 0x20 && !(0xD800..0xE000).contains(&unit) && unit < 0xFFFE {
                cur.push(unit);
            } else {
                if cur.len() >= min_chars {
                    runs.push(String::from_utf16_lossy(&cur));
                }
                cur.clear();
            }
            i += 2;
        }
        if cur.len() >= min_chars {
            runs.push(String::from_utf16_lossy(&cur));
        }
    }
    runs
}

/// Orders `.lnk` file names to match Windows' `Taskband\Favorites` record order, appending any
/// remaining shortcuts alphabetically at the end.
#[must_use]
pub(crate) fn order_shortcut_names(names: &[String], records: &[TaskbandRecord]) -> Vec<usize> {
    let lower_names: Vec<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
    let mut used = vec![false; names.len()];
    let mut order = Vec::with_capacity(names.len());

    for rec in records {
        let mut best: Option<(usize, usize)> = None;
        for (idx, lname) in lower_names.iter().enumerate() {
            if used[idx] {
                continue;
            }
            let matched = rec
                .texts
                .iter()
                .any(|t| t.to_ascii_lowercase().ends_with(lname));
            if matched && best.is_none_or(|(_, blen)| lname.len() > blen) {
                best = Some((idx, lname.len()));
            }
        }
        if let Some((idx, _)) = best {
            used[idx] = true;
            order.push(idx);
        }
    }

    let mut rest: Vec<usize> = (0..names.len()).filter(|&i| !used[i]).collect();
    rest.sort_by(|&a, &b| lower_names[a].cmp(&lower_names[b]));
    order.extend(rest);
    order
}

/// Returns `true` when `path` is a Windows MSI advertised shortcut stub under `\Windows\Installer\`.
#[cfg(windows)]
#[must_use]
pub(crate) fn is_msi_advertised_target(path: &std::path::Path) -> bool {
    path.to_string_lossy()
        .to_ascii_lowercase()
        .contains(r"\windows\installer\")
}

/// Discovers default pinned apps off the UI thread: imports the user's real Windows taskbar pinned
/// shortcuts in their `Taskband\Favorites` order (skipping File Explorer), and ensures Arke Files
/// is present once without duplicating an existing `Arke.lnk` pin.
#[must_use]
pub(crate) fn discover_windows_taskbar_pins() -> Vec<PinnedApp> {
    let mut out = Vec::new();
    let mut seen_keys = BTreeSet::new();
    let mut has_arke = false;

    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let dir = PathBuf::from(appdata)
                .join("Microsoft")
                .join("Internet Explorer")
                .join("Quick Launch")
                .join("User Pinned")
                .join("TaskBar");
            if let Ok(entries) = std::fs::read_dir(&dir) {
                let mut lnks: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
                    })
                    .collect();
                lnks.sort();
                let names: Vec<String> = lnks
                    .iter()
                    .map(|p| {
                        p.file_name()
                            .map_or_default(|n| n.to_string_lossy().into_owned())
                    })
                    .collect();
                let records = read_taskband_blob().map_or_default(|b| parse_taskband_favorites(&b));
                let ordered_indices = order_shortcut_names(&names, &records);

                for idx in ordered_indices {
                    let lnk_path = &lnks[idx];
                    let display = lnk_path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("App")
                        .trim()
                        .to_owned();
                    // Skip Windows Explorer pin (Arke replaces it!).
                    if display.eq_ignore_ascii_case("File Explorer") {
                        continue;
                    }
                    let (resolved, args) = read_lnk_details(lnk_path);
                    // For MSI advertised stubs (`\Windows\Installer\...`) or URL/shell shortcuts
                    // without a file target, keep the `.lnk` path so ShellExecute launches cleanly.
                    let use_resolved = resolved
                        .as_deref()
                        .is_some_and(|p| !is_msi_advertised_target(p));
                    let (group_target, launch_args) = if use_resolved {
                        (
                            resolved
                                .as_deref()
                                .unwrap_or(lnk_path)
                                .to_string_lossy()
                                .into_owned(),
                            args,
                        )
                    } else {
                        (lnk_path.to_string_lossy().into_owned(), String::new())
                    };
                    if display.eq_ignore_ascii_case("Arke")
                        || group_target.to_ascii_lowercase().ends_with(r"\arke.exe")
                    {
                        has_arke = true;
                    }
                    let key = normalize_app_key(&group_target);
                    if !seen_keys.insert(key.clone()) {
                        continue;
                    }
                    out.push(PinnedApp {
                        id: key,
                        name: display,
                        target: group_target,
                        args: launch_args,
                    });
                }
            }
        }
    }

    if !has_arke && let Some(arke) = crate::host::find_arke_exe() {
        let target = arke.to_string_lossy().into_owned();
        let key = normalize_app_key(&target);
        if seen_keys.insert(key.clone()) {
            out.insert(
                0,
                PinnedApp {
                    id: key,
                    name: "Arke".to_owned(),
                    target,
                    args: String::new(),
                },
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = has_arke;
    }

    out
}

/// Resolves a Windows `.lnk` file to its target executable path when it points to an existing file.
#[cfg(windows)]
#[must_use]
pub(crate) fn resolve_lnk_target(lnk: &std::path::Path) -> Option<PathBuf> {
    read_lnk_details(lnk).0
}

#[cfg(windows)]
fn read_lnk_details(lnk: &std::path::Path) -> (Option<PathBuf>, String) {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, IPersistFile, STGM_READ,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{Interface as _, PCWSTR};

    struct ComScope(bool);
    impl Drop for ComScope {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: balances the successful `CoInitializeEx` call on this thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    // SAFETY: initializes STA COM for reading `.lnk` via built-in `ShellLink`.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let _com = ComScope(hr.is_ok());

    // SAFETY: built-in Windows `ShellLink` COM class on an initialized thread.
    let Ok(shell_link): windows::core::Result<IShellLinkW> =
        (unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) })
    else {
        return (None, String::new());
    };
    let Ok(file): windows::core::Result<IPersistFile> = shell_link.cast() else {
        return (None, String::new());
    };
    let path_w = arke_core::wide(lnk.as_os_str());
    // SAFETY: `path_w` is NUL-terminated UTF-16 and lives across `IPersistFile::Load`.
    if unsafe { file.Load(PCWSTR(path_w.as_ptr()), STGM_READ) }.is_err() {
        return (None, String::new());
    }

    let mut buf = vec![0u16; 4096];
    // SAFETY: `buf` is writable for its whole length; no `WIN32_FIND_DATAW` requested.
    let target = if unsafe { shell_link.GetPath(&mut buf, std::ptr::null_mut(), 0) }.is_ok() {
        buf.iter()
            .position(|&c| c == 0)
            .filter(|&len| len > 0)
            .map(|len| PathBuf::from(String::from_utf16_lossy(&buf[..len])))
            .filter(|p| p.is_file())
    } else {
        None
    };

    let mut arg_buf = vec![0u16; 2048];
    // SAFETY: `arg_buf` is writable for its whole length.
    let args = if unsafe { shell_link.GetArguments(&mut arg_buf) }.is_ok() {
        let len = arg_buf.iter().position(|&c| c == 0).unwrap_or(0);
        String::from_utf16_lossy(&arg_buf[..len])
    } else {
        String::new()
    };

    (target, args)
}

#[cfg(windows)]
fn read_taskband_blob() -> Option<Vec<u8>> {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, RRF_RT_REG_BINARY, RegCloseKey, RegGetValueW,
        RegOpenKeyExW,
    };
    use windows::core::{PCWSTR, w};

    const SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Taskband";
    let wide_sub = arke_core::wide(SUBKEY);
    let mut hkey = HKEY::default();
    // SAFETY: `wide_sub` is NUL-terminated UTF-16 and `hkey` is a valid out-pointer.
    if unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(wide_sub.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE,
            &raw mut hkey,
        )
    } != ERROR_SUCCESS
    {
        return None;
    }

    let mut len = 0u32;
    // SAFETY: querying byte size of `Favorites` REG_BINARY value.
    let status = unsafe {
        RegGetValueW(
            hkey,
            None,
            w!("Favorites"),
            RRF_RT_REG_BINARY,
            None,
            None,
            Some(&raw mut len),
        )
    };
    let result = if status == ERROR_SUCCESS && len > 0 && len <= 256 * 1024 {
        let mut buf = vec![0u8; len as usize];
        let mut out_len = len;
        // SAFETY: `buf` is writable for `out_len` bytes.
        let ok = unsafe {
            RegGetValueW(
                hkey,
                None,
                w!("Favorites"),
                RRF_RT_REG_BINARY,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&raw mut out_len),
            )
        } == ERROR_SUCCESS;
        ok.then(|| {
            buf.truncate(out_len as usize);
            buf
        })
    } else {
        None
    };

    // SAFETY: closing the `HKEY` opened above.
    let _ = unsafe { RegCloseKey(hkey) };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_taskband_blob_and_orders_shortcuts() {
        let mut blob = Vec::new();
        for name in ["Google Chrome.lnk", "Code.lnk"] {
            let mut rec: Vec<u8> = Vec::new();
            for u in name.encode_utf16() {
                rec.extend_from_slice(&u.to_le_bytes());
            }
            rec.extend_from_slice(&[0, 0]);
            blob.push(0x00);
            blob.extend_from_slice(&(rec.len() as u32).to_le_bytes());
            blob.extend_from_slice(&rec);
        }
        blob.push(0xFF);

        let records = parse_taskband_favorites(&blob);
        assert_eq!(records.len(), 2);

        let names = vec![
            "Code.lnk".to_owned(),
            "Google Chrome.lnk".to_owned(),
            "Notepad.lnk".to_owned(),
        ];
        assert_eq!(order_shortcut_names(&names, &records), vec![1, 0, 2]);
    }
}
