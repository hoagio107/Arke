// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Native Windows NTFS links (Hard Link, Directory Junction, Symbolic Link) and custom folder
//! icons via `desktop.ini` + `SHChangeNotify`.
//!
//! - Hard links (`CreateHardLink` / `std::fs::hard_link`) and directory junctions
//!   (`FSCTL_SET_REPARSE_POINT` with `IO_REPARSE_TAG_MOUNT_POINT`) require **zero Administrator
//!   privileges** on NTFS.
//! - Symbolic links pass `SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE` so Windows 10/11
//!   Developer Mode works without elevation; otherwise returns the OS privilege error.

use std::io;
use std::path::Path;

use arke_core::wide;
use windows::Win32::Foundation::GENERIC_WRITE;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, CreateSymbolicLinkW, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileAttributesW, INVALID_FILE_ATTRIBUTES, OPEN_EXISTING,
    SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE, SYMBOLIC_LINK_FLAG_DIRECTORY,
    SYMBOLIC_LINK_FLAGS, SetFileAttributesW,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;
use windows::Win32::UI::Shell::{SHCNE_UPDATEITEM, SHCNF_PATHW, SHChangeNotify};
use windows::core::{Owned, PCWSTR};

/// `IO_REPARSE_TAG_MOUNT_POINT` (NTFS directory junction).
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
/// Windows kernel hard limit on `REPARSE_DATA_BUFFER` payload size (`MAXIMUM_REPARSE_DATA_BUFFER_SIZE`).
const MAXIMUM_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;
/// Maximum `desktop.ini` bytes read (64 KiB is far above any real shell customization file).
const MAX_DESKTOP_INI_BYTES: u64 = 64 * 1024;

/// Converts a `windows::core::Error` (HRESULT) to an `io::Error` preserving Win32 codes.
fn win_err_to_io(err: &windows::core::Error) -> io::Error {
    let hr = err.code().0.cast_unsigned();
    if (hr & 0xFFFF_0000) == 0x8007_0000 {
        io::Error::from_raw_os_error((hr & 0xFFFF).cast_signed())
    } else {
        io::Error::other(err.to_string())
    }
}

/// Creates an NTFS hard link at `link` pointing to existing file `target` on the same volume.
pub fn create_hard_link(link: &Path, target: &Path) -> io::Result<()> {
    std::fs::hard_link(target, link)
}

/// Creates a symbolic link at `link` pointing to `target` (file or directory).
///
/// Uses `SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE` so Developer Mode requires no elevation.
pub fn create_symlink(link: &Path, target: &Path, is_dir: bool) -> io::Result<()> {
    let link_w = wide(link);
    let target_w = wide(target);
    let mut flags = SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE;
    if is_dir {
        flags |= SYMBOLIC_LINK_FLAG_DIRECTORY;
    }
    // SAFETY: `link_w` and `target_w` are NUL-terminated UTF-16 paths.
    let ok = unsafe {
        CreateSymbolicLinkW(
            PCWSTR(link_w.as_ptr()),
            PCWSTR(target_w.as_ptr()),
            SYMBOLIC_LINK_FLAGS(flags.0),
        )
    };
    if ok {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Creates an NTFS directory junction at `link` pointing to local directory `target` without
/// requiring administrator privileges.
pub fn create_junction(link: &Path, target: &Path) -> io::Result<()> {
    let resolved = std::fs::canonicalize(target)?;
    if !resolved.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory junction target must be a directory",
        ));
    }
    let raw_target = resolved.to_string_lossy();
    if raw_target.starts_with(r"\\?\UNC\")
        || raw_target.starts_with(r"\\") && !raw_target.starts_with(r"\\?\")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "NTFS directory junctions cannot target remote network shares",
        ));
    }
    let clean_target = raw_target
        .strip_prefix(r"\\?\")
        .unwrap_or(&raw_target)
        .to_owned();
    let subst = format!(r"\??\{clean_target}");

    std::fs::create_dir(link)?;
    if let Err(err) = attach_mount_point(link, &subst, &clean_target) {
        let _ = std::fs::remove_dir(link);
        return Err(err);
    }
    Ok(())
}

fn attach_mount_point(link: &Path, substitute_name: &str, print_name: &str) -> io::Result<()> {
    let sub_u16: Vec<u16> = substitute_name.encode_utf16().collect();
    let prt_u16: Vec<u16> = print_name.encode_utf16().collect();
    let sub_bytes = sub_u16.len().saturating_mul(2);
    let prt_bytes = prt_u16.len().saturating_mul(2);
    // REPARSE_DATA_BUFFER header (8) + MountPoint header (8) + sub + NUL + prt + NUL.
    let data_len = 8usize
        .saturating_add(sub_bytes)
        .saturating_add(2)
        .saturating_add(prt_bytes)
        .saturating_add(2);
    let total_len = 8usize.saturating_add(data_len);
    if total_len > MAXIMUM_REPARSE_DATA_BUFFER_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "junction target path exceeds Windows reparse buffer limit",
        ));
    }
    let data_len_u16 = u16::try_from(data_len).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("reparse data length overflow: {err}"),
        )
    })?;
    let sub_bytes_u16 = u16::try_from(sub_bytes).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("substitute path overflow: {err}"),
        )
    })?;
    let prt_off_u16 = u16::try_from(sub_bytes + 2).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("print offset overflow: {err}"),
        )
    })?;
    let prt_bytes_u16 = u16::try_from(prt_bytes).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("print path overflow: {err}"),
        )
    })?;

    let link_w = wide(link);
    // SAFETY: opens the freshly created directory with reparse-point & backup semantics.
    let raw_handle = unsafe {
        CreateFileW(
            PCWSTR(link_w.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .map_err(|e| win_err_to_io(&e))?;
    // SAFETY: `CreateFileW` returned a newly opened owned handle.
    let handle = unsafe { Owned::new(raw_handle) };

    // Use 4-byte-aligned storage for REPARSE_DATA_BUFFER.
    let mut words = Vec::<u32>::with_capacity(total_len.div_ceil(4));
    let mut bytes = Vec::with_capacity(total_len);
    bytes.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    bytes.extend_from_slice(&data_len_u16.to_le_bytes());
    bytes.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    bytes.extend_from_slice(&0u16.to_le_bytes()); // SubstituteNameOffset
    bytes.extend_from_slice(&sub_bytes_u16.to_le_bytes()); // SubstituteNameLength
    bytes.extend_from_slice(&prt_off_u16.to_le_bytes()); // PrintNameOffset
    bytes.extend_from_slice(&prt_bytes_u16.to_le_bytes()); // PrintNameLength
    for u in sub_u16 {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    bytes.extend_from_slice(&0u16.to_le_bytes());
    for u in prt_u16 {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    bytes.extend_from_slice(&0u16.to_le_bytes());
    for chunk in bytes.chunks(4) {
        let mut w = [0u8; 4];
        w[..chunk.len()].copy_from_slice(chunk);
        words.push(u32::from_le_bytes(w));
    }

    let mut returned = 0u32;
    // SAFETY: `words` is 4-byte aligned and holds a validated `REPARSE_DATA_BUFFER` of `total_len` bytes.
    unsafe {
        DeviceIoControl(
            *handle,
            FSCTL_SET_REPARSE_POINT,
            Some(words.as_ptr().cast()),
            total_len as u32,
            None,
            0,
            Some(&raw mut returned),
            None,
        )
    }
    .map_err(|e| win_err_to_io(&e))?;
    Ok(())
}

fn read_ini_bounded(path: &Path) -> io::Result<Option<String>> {
    use std::io::Read as _;
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut bytes = Vec::new();
    file.take(MAX_DESKTOP_INI_BYTES).read_to_end(&mut bytes)?;
    Ok(Some(decode_ini_bytes(&bytes)))
}

/// Reads the custom folder icon configured in `dir\desktop.ini` (`IconResource` or `IconFile`),
/// if any.
#[must_use]
pub fn read_folder_icon(dir: &Path) -> Option<String> {
    let text = read_ini_bounded(&dir.join("desktop.ini")).ok()??;
    let mut in_shell = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_shell = trimmed.eq_ignore_ascii_case("[.ShellClassInfo]");
            continue;
        }
        if !in_shell {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once('=') {
            let k = key.trim();
            if k.eq_ignore_ascii_case("IconResource") || k.eq_ignore_ascii_case("IconFile") {
                let v = val.trim();
                if !v.is_empty() {
                    return Some(v.to_owned());
                }
            }
        }
    }
    None
}

/// Sets a custom folder icon on `dir` via `desktop.ini` (`IconResource=<icon_path>,<icon_index>`),
/// applies the required NTFS attributes, and notifies the Windows Shell.
pub fn set_folder_icon(dir: &Path, icon_path: &Path, icon_index: i32) -> io::Result<()> {
    let path_str = icon_path.to_string_lossy();
    if path_str.is_empty() || path_str.contains(['\r', '\n', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "folder icon path contains invalid control characters",
        ));
    }
    let ini = dir.join("desktop.ini");
    let existing = read_ini_bounded(&ini)?;
    let updated = update_desktop_ini(
        existing.as_deref(),
        Some(&format!("{path_str},{icon_index}")),
    );
    let prev_attrs = existing.as_ref().and_then(|_| get_attrs(&ini));
    if prev_attrs.is_some() {
        clear_file_attrs(&ini);
    }
    if let Err(err) = write_utf16_le_bom(&ini, &updated) {
        if let Some(attrs) = prev_attrs {
            let _ = set_attrs(&ini, attrs);
        }
        return Err(err);
    }
    set_attrs(&ini, FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0)?;
    add_dir_readonly(dir)?;
    notify_shell_item(dir);
    Ok(())
}

/// Clears any custom folder icon from `dir\desktop.ini` (deleting `desktop.ini` if empty) and
/// notifies the Windows Shell.
pub fn clear_folder_icon(dir: &Path) -> io::Result<()> {
    let ini = dir.join("desktop.ini");
    let Some(existing) = read_ini_bounded(&ini)? else {
        notify_shell_item(dir);
        return Ok(());
    };
    let updated = update_desktop_ini(Some(&existing), None);
    let prev_attrs = get_attrs(&ini);
    clear_file_attrs(&ini);
    if updated.trim().is_empty() {
        if let Err(err) = std::fs::remove_file(&ini) {
            if let Some(attrs) = prev_attrs {
                let _ = set_attrs(&ini, attrs);
            }
            return Err(err);
        }
        remove_dir_readonly(dir);
    } else {
        if let Err(err) = write_utf16_le_bom(&ini, &updated) {
            if let Some(attrs) = prev_attrs {
                let _ = set_attrs(&ini, attrs);
            }
            return Err(err);
        }
        set_attrs(&ini, FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0)?;
    }
    notify_shell_item(dir);
    Ok(())
}

fn decode_ini_bytes(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        String::from_utf16_lossy(&units)
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_be_bytes(c))
            .collect();
        String::from_utf16_lossy(&units)
    } else if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        String::from_utf8_lossy(&bytes[3..]).into_owned()
    } else if let Ok(utf8) = std::str::from_utf8(bytes) {
        utf8.to_owned()
    } else {
        // Legacy Windows ANSI (CP_ACP = 0) `desktop.ini`.
        super::text::decode(bytes, 0)
    }
}

fn write_utf16_le_bom(path: &Path, content: &str) -> io::Result<()> {
    let mut out = Vec::with_capacity(2 + content.len() * 2);
    out.extend_from_slice(&[0xFF, 0xFE]);
    for unit in content.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(path, out)
}

fn update_desktop_ini(existing: Option<&str>, icon_resource: Option<&str>) -> String {
    let mut shell_lines: Vec<String> = Vec::new();
    let mut other_lines: Vec<String> = Vec::new();
    let mut in_shell = false;
    if let Some(text) = existing {
        for raw in text.lines() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                in_shell = trimmed.eq_ignore_ascii_case("[.ShellClassInfo]");
                if !in_shell {
                    other_lines.push(trimmed.to_owned());
                }
                continue;
            }
            if in_shell {
                let is_icon_key = trimmed.split_once('=').is_some_and(|(k, _)| {
                    let k = k.trim();
                    k.eq_ignore_ascii_case("IconResource")
                        || k.eq_ignore_ascii_case("IconFile")
                        || k.eq_ignore_ascii_case("IconIndex")
                });
                if !is_icon_key {
                    shell_lines.push(trimmed.to_owned());
                }
            } else {
                other_lines.push(trimmed.to_owned());
            }
        }
    }
    if let Some(res) = icon_resource {
        shell_lines.push(format!("IconResource={res}"));
    }
    let mut out = String::new();
    if !shell_lines.is_empty() {
        out.push_str("[.ShellClassInfo]\r\n");
        for line in shell_lines {
            out.push_str(&line);
            out.push_str("\r\n");
        }
    }
    for line in other_lines {
        out.push_str(&line);
        out.push_str("\r\n");
    }
    out
}

fn get_attrs(path: &Path) -> Option<u32> {
    let w = wide(path);
    // SAFETY: `w` is NUL-terminated.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
    (attrs != INVALID_FILE_ATTRIBUTES).then_some(attrs)
}

fn clear_file_attrs(path: &Path) {
    let w = wide(path);
    // SAFETY: `w` is NUL-terminated.
    let _ = unsafe { SetFileAttributesW(PCWSTR(w.as_ptr()), FILE_ATTRIBUTE_NORMAL) };
}

fn set_attrs(path: &Path, attrs: u32) -> io::Result<()> {
    let w = wide(path);
    // SAFETY: `w` is NUL-terminated.
    unsafe {
        SetFileAttributesW(
            PCWSTR(w.as_ptr()),
            windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(attrs),
        )
    }
    .map_err(|e| win_err_to_io(&e))
}

fn add_dir_readonly(dir: &Path) -> io::Result<()> {
    let w = wide(dir);
    // SAFETY: `w` is NUL-terminated.
    let cur = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
    if cur == INVALID_FILE_ATTRIBUTES {
        return Err(io::Error::last_os_error());
    }
    set_attrs(dir, cur | FILE_ATTRIBUTE_READONLY.0)
}

fn remove_dir_readonly(dir: &Path) {
    let w = wide(dir);
    // SAFETY: `w` is NUL-terminated.
    let cur = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
    if cur != INVALID_FILE_ATTRIBUTES {
        let _ = set_attrs(dir, cur & !FILE_ATTRIBUTE_READONLY.0);
    }
}

fn notify_shell_item(path: &Path) {
    let w = wide(path);
    // SAFETY: `w` is NUL-terminated UTF-16 matching `SHCNF_PATHW`.
    unsafe {
        SHChangeNotify(SHCNE_UPDATEITEM, SHCNF_PATHW, Some(w.as_ptr().cast()), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_hard_link_and_directory_junction_without_admin() {
        let dir = tempfile::tempdir().unwrap();
        let src_file = dir.path().join("orig.txt");
        std::fs::write(&src_file, b"hello link").unwrap();
        let hard = dir.path().join("hard.txt");
        create_hard_link(&hard, &src_file).unwrap();
        assert_eq!(std::fs::read(&hard).unwrap(), b"hello link");

        let src_dir = dir.path().join("target_dir");
        std::fs::create_dir(&src_dir).unwrap();
        std::fs::write(src_dir.join("inside.txt"), b"from junction").unwrap();
        let junc = dir.path().join("my_junction");
        create_junction(&junc, &src_dir).unwrap();
        assert_eq!(
            std::fs::read(junc.join("inside.txt")).unwrap(),
            b"from junction"
        );
        // Clean up junction before TempDir drop.
        std::fs::remove_dir(&junc).unwrap();
    }

    #[test]
    fn sets_reads_and_clears_folder_icon_preserving_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Styled");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(
            folder.join("desktop.ini"),
            "[.ShellClassInfo]\r\nLocalizedResourceName=Custom\r\n",
        )
        .unwrap();

        let icon = Path::new(r"C:\Windows\System32\shell32.dll");
        set_folder_icon(&folder, icon, 4).unwrap();
        assert_eq!(
            read_folder_icon(&folder).as_deref(),
            Some(r"C:\Windows\System32\shell32.dll,4")
        );

        clear_folder_icon(&folder).unwrap();
        assert_eq!(read_folder_icon(&folder), None);
        // Preserved LocalizedResourceName in desktop.ini!
        let remaining = decode_ini_bytes(&std::fs::read(folder.join("desktop.ini")).unwrap());
        assert!(remaining.contains("LocalizedResourceName=Custom"));
    }
}
