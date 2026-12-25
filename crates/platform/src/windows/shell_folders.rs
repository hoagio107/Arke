// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Resolves Windows `shell:<Name>` URIs and `knownfolder:{GUID}` identifiers to real
//! filesystem paths via `SHGetKnownFolderPath`.
//!
//! Lets Arke open ~40 standard Windows Known Folders (`shell:Startup`, `shell:SendTo`,
//! `shell:Downloads`, `shell:AppData`, `shell:Fonts`, `shell:Screenshots`, `shell:Libraries`, ...)
//! directly instead of falling back to Windows File Explorer.

use std::path::PathBuf;

use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_AccountPictures, FOLDERID_AdminTools, FOLDERID_AppDataDesktop, FOLDERID_CameraRoll,
    FOLDERID_CommonAdminTools, FOLDERID_CommonPrograms, FOLDERID_CommonStartMenu,
    FOLDERID_CommonStartup, FOLDERID_CommonTemplates, FOLDERID_Contacts, FOLDERID_Cookies,
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Favorites, FOLDERID_Fonts,
    FOLDERID_History, FOLDERID_InternetCache, FOLDERID_Libraries, FOLDERID_Links,
    FOLDERID_LocalAppData, FOLDERID_LocalAppDataLow, FOLDERID_Music, FOLDERID_NetHood,
    FOLDERID_Pictures, FOLDERID_PrintHood, FOLDERID_Profile, FOLDERID_ProgramData,
    FOLDERID_ProgramFiles, FOLDERID_ProgramFilesCommon, FOLDERID_ProgramFilesCommonX86,
    FOLDERID_ProgramFilesX86, FOLDERID_Programs, FOLDERID_Public, FOLDERID_PublicDesktop,
    FOLDERID_PublicDocuments, FOLDERID_PublicDownloads, FOLDERID_PublicMusic,
    FOLDERID_PublicPictures, FOLDERID_PublicVideos, FOLDERID_QuickLaunch, FOLDERID_Recent,
    FOLDERID_RoamingAppData, FOLDERID_SavedGames, FOLDERID_SavedPictures, FOLDERID_SavedSearches,
    FOLDERID_Screenshots, FOLDERID_SendTo, FOLDERID_StartMenu, FOLDERID_Startup, FOLDERID_System,
    FOLDERID_SystemX86, FOLDERID_Templates, FOLDERID_UserProfiles, FOLDERID_Videos,
    FOLDERID_Windows, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};
use windows::core::GUID;

/// Queries `SHGetKnownFolderPath` for `id`, returning `None` if the folder is virtual or absent.
fn known_folder_path(id: &GUID) -> Option<PathBuf> {
    // SAFETY: `SHGetKnownFolderPath` allocates a wide string freed via `CoTaskMemFree`.
    let raw = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }.ok()?;
    // SAFETY: `raw` is a NUL-terminated UTF-16 string allocated by `SHGetKnownFolderPath`.
    let text = unsafe { raw.to_string() }.ok();
    // SAFETY: `raw` was returned by `SHGetKnownFolderPath`.
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    text.filter(|s| !s.is_empty()).map(PathBuf::from)
}

/// Parses a standard Windows GUID string (`{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}` or without
/// braces) into a [`GUID`].
pub fn parse_guid(text: &str) -> Option<GUID> {
    let trimmed = text.trim();
    let inner = if let Some(rest) = trimmed.strip_prefix('{') {
        rest.strip_suffix('}')?
    } else {
        trimmed
    };
    if !inner.is_ascii() {
        return None;
    }
    let mut parts = inner.split('-');
    let p1 = parts.next()?;
    let p2 = parts.next()?;
    let p3 = parts.next()?;
    let p4 = parts.next()?;
    let p5 = parts.next()?;
    if parts.next().is_some()
        || p1.len() != 8
        || p2.len() != 4
        || p3.len() != 4
        || p4.len() != 4
        || p5.len() != 12
        || ![p1, p2, p3, p4, p5]
            .iter()
            .all(|p| p.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    let d1 = u32::from_str_radix(p1, 16).ok()?;
    let d2 = u16::from_str_radix(p2, 16).ok()?;
    let d3 = u16::from_str_radix(p3, 16).ok()?;
    let hex_byte = |s: &str| u8::from_str_radix(s, 16).ok();
    let d4 = [
        hex_byte(&p4[0..2])?,
        hex_byte(&p4[2..4])?,
        hex_byte(&p5[0..2])?,
        hex_byte(&p5[2..4])?,
        hex_byte(&p5[4..6])?,
        hex_byte(&p5[6..8])?,
        hex_byte(&p5[8..10])?,
        hex_byte(&p5[10..12])?,
    ];
    Some(GUID::from_values(d1, d2, d3, d4))
}

/// Resolves a `knownfolder:{GUID}` or bare `{GUID}` string via `SHGetKnownFolderPath`.
#[must_use]
pub fn resolve_known_folder_guid(guid_text: &str) -> Option<PathBuf> {
    let trimmed = guid_text.trim();
    let stripped = if trimmed
        .get(..12)
        .is_some_and(|p| p.eq_ignore_ascii_case("knownfolder:"))
    {
        &trimmed[12..]
    } else {
        trimmed
    };
    let guid = parse_guid(stripped)?;
    known_folder_path(&guid)
}

/// Maps a canonical `shell:<Name>` name (already stripped of `shell:`) to its Known Folder GUID.
fn lookup_shell_name(name: &str) -> Option<GUID> {
    // Normalize spaces, hyphens, and case so both `Common Startup` and `CommonStartup` match.
    let key: String = name
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
        .flat_map(char::to_lowercase)
        .collect();
    let guid = match key.as_str() {
        "desktop" => FOLDERID_Desktop,
        "downloads" => FOLDERID_Downloads,
        "personal" | "mydocuments" | "documents" => FOLDERID_Documents,
        "mypictures" | "pictures" => FOLDERID_Pictures,
        "mymusic" | "music" => FOLDERID_Music,
        "myvideo" | "myvideos" | "videos" => FOLDERID_Videos,
        "profile" | "userprofile" => FOLDERID_Profile,
        "userprofiles" | "users" => FOLDERID_UserProfiles,
        "appdata" | "roamingappdata" => FOLDERID_RoamingAppData,
        "localappdata" => FOLDERID_LocalAppData,
        "localappdatalow" => FOLDERID_LocalAppDataLow,
        "startup" => FOLDERID_Startup,
        "commonstartup" => FOLDERID_CommonStartup,
        "startmenu" => FOLDERID_StartMenu,
        "commonstartmenu" => FOLDERID_CommonStartMenu,
        "programs" => FOLDERID_Programs,
        "commonprograms" => FOLDERID_CommonPrograms,
        "sendto" => FOLDERID_SendTo,
        "recent" => FOLDERID_Recent,
        "templates" => FOLDERID_Templates,
        "commontemplates" => FOLDERID_CommonTemplates,
        "fonts" => FOLDERID_Fonts,
        "windows" => FOLDERID_Windows,
        "system" => FOLDERID_System,
        "systemx86" => FOLDERID_SystemX86,
        "programfiles" => FOLDERID_ProgramFiles,
        "programfilesx86" => FOLDERID_ProgramFilesX86,
        "programfilescommon" | "commonprogramfiles" => FOLDERID_ProgramFilesCommon,
        "programfilescommonx86" | "commonprogramfilesx86" => FOLDERID_ProgramFilesCommonX86,
        "commonappdata" | "programdata" => FOLDERID_ProgramData,
        "public" => FOLDERID_Public,
        "commondesktop" | "publicdesktop" => FOLDERID_PublicDesktop,
        "commondocuments" | "publicdocuments" => FOLDERID_PublicDocuments,
        "commondownloads" | "publicdownloads" => FOLDERID_PublicDownloads,
        "commonpictures" | "publicpictures" => FOLDERID_PublicPictures,
        "commonmusic" | "publicmusic" => FOLDERID_PublicMusic,
        "commonvideo" | "commonvideos" | "publicvideos" => FOLDERID_PublicVideos,
        "screenshots" => FOLDERID_Screenshots,
        "cameraroll" => FOLDERID_CameraRoll,
        "savedpictures" => FOLDERID_SavedPictures,
        "accountpictures" => FOLDERID_AccountPictures,
        "savedgames" => FOLDERID_SavedGames,
        "links" => FOLDERID_Links,
        "favorites" => FOLDERID_Favorites,
        "searches" | "savedsearches" => FOLDERID_SavedSearches,
        "contacts" => FOLDERID_Contacts,
        "quicklaunch" => FOLDERID_QuickLaunch,
        "libraries" => FOLDERID_Libraries,
        "admintools" | "administrativetools" => FOLDERID_AdminTools,
        "commonadmintools" | "commonadministrativetools" => FOLDERID_CommonAdminTools,
        "cache" | "internetcache" => FOLDERID_InternetCache,
        "cookies" => FOLDERID_Cookies,
        "history" => FOLDERID_History,
        "nethood" => FOLDERID_NetHood,
        "printhood" => FOLDERID_PrintHood,
        "appdatadesktop" => FOLDERID_AppDataDesktop,
        _ => return None,
    };
    Some(guid)
}

/// Resolves a `shell:<Name>` (or `shell:<Name>\sub\path`) string to a real local directory path.
/// Returns `None` for non-`shell:` strings, Home/Recycle Bin (handled by `takeover`), or virtual
/// shell namespaces without a filesystem folder (Control Panel, AppsFolder, Network, ...).
#[must_use]
pub fn resolve_shell_uri(input: &str) -> Option<PathBuf> {
    let trimmed = input.trim().trim_matches('"').trim();
    let prefix = trimmed.get(..6)?;
    if !prefix.eq_ignore_ascii_case("shell:") {
        return None;
    }
    let rest = &trimmed[6..];
    if rest.starts_with("::") {
        return None;
    }
    // Allow optional subpath like `shell:AppData\Arke`.
    let (name, tail) = match rest.find(['\\', '/']) {
        Some(sep) => (&rest[..sep], Some(&rest[sep + 1..])),
        None => (rest, None),
    };
    let guid = lookup_shell_name(name)?;
    let mut base = known_folder_path(&guid)?;
    if let Some(tail) = tail {
        for part in tail.split(['\\', '/']).filter(|s| !s.is_empty()) {
            // Reject traversal segments or drive prefixes (`shell:AppData\C:\Windows`) that would
            // escape or replace `base`.
            if part == "." || part == ".." || part.contains(':') {
                return None;
            }
            base.push(part);
        }
    }
    Some(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_and_invalid_guids() {
        let g = parse_guid("{FDD39AD0-238F-46AF-ADB4-6C85480369C7}").unwrap();
        assert_eq!(g, FOLDERID_Documents);
        assert!(parse_guid("not-a-guid").is_none());
        assert!(parse_guid("{FDD39AD0-238F-46AF-ADB4-6C85}").is_none());
        // Multi-byte UTF-8 segment with byte length 4 must return None without panicking.
        assert!(parse_guid("{00000000-0000-0000-aéa-000000000000}").is_none());
        assert!(parse_guid("{+0000000-0000-0000-0000-000000000000}").is_none());
        assert!(resolve_shell_uri(r"shell:AppData\C:\Windows").is_none());
        assert!(resolve_shell_uri(r"shell:AppData\..\Windows").is_none());
    }

    #[test]
    fn resolves_common_shell_uris_on_windows() {
        let windows = resolve_shell_uri("shell:Windows").unwrap();
        assert!(
            windows.is_dir(),
            "expected Windows dir: {}",
            windows.display()
        );
        let startup = resolve_shell_uri("shell:Startup").unwrap();
        assert!(!startup.as_os_str().is_empty());
        let with_sub = resolve_shell_uri(r"shell:AppData\Arke").unwrap();
        assert!(with_sub.ends_with("Arke"));
        assert!(resolve_shell_uri("shell:ControlPanelFolder").is_none());
        assert!(resolve_shell_uri(r"C:\Windows").is_none());
    }
}
