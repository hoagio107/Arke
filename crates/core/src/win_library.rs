// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Pure-Rust parser for Windows Library definition files (`.library-ms`).
//!
//! Windows Libraries (stored in `%APPDATA%\Microsoft\Windows\Libraries\*.library-ms`) are small
//! XML files listing one or more folder locations under `<simpleLocation><url>...</url>` as either
//! `knownfolder:{GUID}`, `file:///...`, or plain local/UNC paths. Parsing them directly lets Arke
//! open Libraries natively without falling back to Windows File Explorer.

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use percent_encoding::percent_decode_str;

/// Hard cap on `.library-ms` file size (real Windows Libraries are < 8 KiB).
const MAX_LIBRARY_BYTES: u64 = 256 * 1024;

/// Whether `path` has the `.library-ms` extension (case-insensitive).
#[must_use]
pub fn is_library_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("library-ms"))
}

/// One raw location declared inside a `.library-ms` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LibraryLocation {
    /// `knownfolder:{GUID}` (resolved via `SHGetKnownFolderPath`).
    KnownFolder(String),
    /// Concrete local or UNC filesystem path.
    FileSystem(PathBuf),
}

/// Parsed `.library-ms` document before resolving `knownfolder:{GUID}` entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WinLibrary {
    /// Display name derived from the file stem (or `<name>` when plain text).
    pub name: String,
    /// Folder locations in document order (deduplicated).
    pub locations: Vec<LibraryLocation>,
}

/// Resolved Windows Library ready for Arke to open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedLibrary {
    /// Display name of the library.
    pub name: String,
    /// Resolved member folder paths (deduplicated).
    pub folders: Vec<PathBuf>,
}

/// Reads and resolves a `.library-ms` file from disk (supports UTF-8, UTF-8 BOM, and UTF-16LE/BE).
///
/// For `.library-ms` files outside the user's Windows Libraries folders (or carrying a
/// `Zone.Identifier` Mark-of-the-Web stream), remote UNC (`\\server\share`) targets are ignored so
/// opening an untrusted downloaded `.library-ms` cannot leak NTLM credentials to an attacker share.
pub fn resolve_library(
    path: &Path,
    resolve_guid: &dyn Fn(&str) -> Option<PathBuf>,
) -> io::Result<ResolvedLibrary> {
    crate::fs::debug_assert_not_ui_thread("resolve_library", path);
    let file = std::fs::File::open(path)?;
    let mut raw = Vec::new();
    file.take(MAX_LIBRARY_BYTES + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_LIBRARY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "library definition exceeds maximum size",
        ));
    }
    let xml = decode_xml_bytes(&raw);
    let fallback = path.file_stem().map_or_else(
        || "Library".to_owned(),
        |s| s.to_string_lossy().into_owned(),
    );
    let parsed = parse_library_xml(&xml, &fallback);
    let allow_unc = is_trusted_library_file(path);
    let mut folders: Vec<PathBuf> = Vec::new();
    for loc in parsed.locations {
        let resolved = match loc {
            LibraryLocation::KnownFolder(guid) => resolve_guid(&guid),
            LibraryLocation::FileSystem(p) => {
                if !allow_unc && is_unc_path(&p) {
                    log::warn!(
                        "win_library: ignoring UNC target {} in untrusted library {}",
                        p.display(),
                        path.display()
                    );
                    None
                } else {
                    Some(p)
                }
            }
        };
        if let Some(folder) = resolved
            && !folders
                .iter()
                .any(|existing| crate::path::same(existing, &folder))
        {
            folders.push(folder);
        }
    }
    Ok(ResolvedLibrary {
        name: parsed.name,
        folders,
    })
}

fn is_unc_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.starts_with(r"\\") || s.starts_with("//")
}

/// Whether `path` lives in the system's Windows Libraries directory and has no Mark-of-the-Web
/// (`Zone.Identifier`) alternate data stream.
fn is_trusted_library_file(path: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut motw = path.as_os_str().to_os_string();
        motw.push(":Zone.Identifier");
        if std::fs::metadata(PathBuf::from(motw)).is_ok() {
            return false;
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            let user_libs = PathBuf::from(appdata)
                .join("Microsoft")
                .join("Windows")
                .join("Libraries");
            if crate::path::is_within(path, &user_libs) {
                return true;
            }
        }
        if let Ok(public) = std::env::var("PUBLIC") {
            let public_libs = PathBuf::from(public).join("Libraries");
            if crate::path::is_within(path, &public_libs) {
                return true;
            }
        }
        false
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Parses `.library-ms` XML text into a [`WinLibrary`].
#[must_use]
pub fn parse_library_xml(xml: &str, fallback_name: &str) -> WinLibrary {
    let extracted = extract_library_fields(xml);
    // Only take `<name>` when it is plain text (not an indirect `@shell32.dll,-34575` resource).
    let name = extracted
        .name
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && !s.starts_with('@'))
        .unwrap_or_else(|| fallback_name.to_owned());

    let mut locations: Vec<LibraryLocation> = Vec::new();
    for raw_url in extracted.urls {
        if let Some(loc) = parse_location_url(&raw_url)
            && !locations.contains(&loc)
        {
            locations.push(loc);
        }
    }
    WinLibrary { name, locations }
}

fn parse_location_url(raw: &str) -> Option<LibraryLocation> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(prefix) = trimmed.get(..12)
        && prefix.eq_ignore_ascii_case("knownfolder:")
    {
        let guid = trimmed[12..].trim();
        if !guid.is_empty() {
            return Some(LibraryLocation::KnownFolder(guid.to_owned()));
        }
        return None;
    }
    if let Some(prefix) = trimmed.get(..7)
        && prefix.eq_ignore_ascii_case("file://")
    {
        let rest = &trimmed[7..];
        let decoded = percent_decode_str(rest)
            .decode_utf8()
            .map_or_else(|_| rest.to_owned(), std::borrow::Cow::into_owned);
        // Strip optional `localhost` authority (`file://localhost/C:/Docs` -> `/C:/Docs`).
        let normalized = if decoded
            .get(..10)
            .is_some_and(|p| p.eq_ignore_ascii_case("localhost/"))
        {
            &decoded[9..]
        } else {
            decoded.as_str()
        };
        let path_str = if let Some(local) = normalized.strip_prefix('/') {
            if cfg!(windows) {
                local.replace('/', "\\")
            } else {
                normalized.to_owned()
            }
        } else if cfg!(windows) {
            // `file://server/share` -> `\\server\share`
            format!(r"\\{}", normalized.replace('/', "\\"))
        } else {
            normalized.to_owned()
        };
        if !path_str.is_empty() {
            return Some(LibraryLocation::FileSystem(PathBuf::from(path_str)));
        }
        return None;
    }
    // Plain local or UNC path (ignore `shell:` / `http:` / `search-ms:` non-filesystem URLs).
    let bytes = trimmed.as_bytes();
    let looks_local = (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || trimmed.starts_with(r"\\")
        || trimmed.starts_with('/');
    looks_local.then(|| LibraryLocation::FileSystem(PathBuf::from(trimmed)))
}

fn decode_xml_bytes(raw: &[u8]) -> String {
    if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Some(rest) = raw.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_be_bytes(c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    let body = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
    String::from_utf8_lossy(body).into_owned()
}

struct LibraryXmlFields {
    name: Option<String>,
    urls: Vec<String>,
}

/// Single-pass XML scanner that skips comments/PIs, respects self-closing tags (`<url/>`),
/// captures `<name>` directly under `<libraryDescription>`, and captures `<url>` inside
/// `<simpleLocation>` (avoiding `<iconReference>` or unrelated elements).
fn extract_library_fields(xml: &str) -> LibraryXmlFields {
    let mut out = LibraryXmlFields {
        name: None,
        urls: Vec::new(),
    };
    let mut stack: Vec<String> = Vec::new();
    let mut text_buf = String::new();
    let mut i = 0usize;
    let bytes = xml.as_bytes();

    while i < bytes.len() {
        if let Some(rel_lt) = xml[i..].find('<') {
            let chunk = &xml[i..i + rel_lt];
            if !chunk.is_empty() && capturing_text(&stack) {
                text_buf.push_str(&unescape_xml(chunk));
            }
            i += rel_lt;
        } else {
            break;
        }

        // XML comments `<!-- ... -->`
        if xml[i..].starts_with("<!--") {
            match xml[i + 4..].find("-->") {
                Some(end) => i += 4 + end + 3,
                None => break,
            }
            continue;
        }
        // CDATA `<![CDATA[ ... ]]>`
        if xml[i..].starts_with("<![CDATA[") {
            match xml[i + 9..].find("]]>") {
                Some(end) => {
                    if capturing_text(&stack) {
                        text_buf.push_str(&xml[i + 9..i + 9 + end]);
                    }
                    i += 9 + end + 3;
                }
                None => break,
            }
            continue;
        }
        // Processing instruction `<? ... ?>`
        if xml[i..].starts_with("<?") {
            match xml[i + 2..].find("?>") {
                Some(end) => i += 2 + end + 2,
                None => break,
            }
            continue;
        }
        // Declarations `<!DOCTYPE ...>` etc.
        if xml[i..].starts_with("<!") {
            match xml[i + 2..].find('>') {
                Some(end) => i += 2 + end + 1,
                None => break,
            }
            continue;
        }

        let Some(gt_rel) = find_tag_end(&xml[i..]) else {
            break;
        };
        let tag_inner = xml[i + 1..i + gt_rel].trim();
        i += gt_rel + 1;

        if let Some(close_name) = tag_inner.strip_prefix('/') {
            let local = local_tag_name(close_name);
            if stack.last().is_some_and(|top| top == &local) {
                finish_element(&stack, &mut text_buf, &mut out);
                stack.pop();
            } else {
                text_buf.clear();
            }
        } else {
            let self_closing = tag_inner.ends_with('/');
            let header = tag_inner.trim_end_matches('/').trim();
            let raw_name = header
                .split(|c: char| c.is_ascii_whitespace())
                .next()
                .unwrap_or_default();
            if raw_name.is_empty() {
                continue;
            }
            let local = local_tag_name(raw_name);
            if !self_closing {
                stack.push(local);
                if capturing_text(&stack) {
                    text_buf.clear();
                }
            }
        }
    }
    out
}

fn find_tag_end(slice: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (idx, b) in slice.bytes().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(idx),
            Some(_) | None => {}
        }
    }
    None
}

fn local_tag_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let local = trimmed.rsplit(':').next().unwrap_or(trimmed);
    local.to_ascii_lowercase()
}

fn capturing_text(stack: &[String]) -> bool {
    is_library_name_path(stack) || is_location_url_path(stack)
}

fn is_library_name_path(stack: &[String]) -> bool {
    stack.len() == 2 && stack[0] == "librarydescription" && stack[1] == "name"
}

fn is_location_url_path(stack: &[String]) -> bool {
    stack.len() >= 2
        && stack[stack.len() - 1] == "url"
        && stack[stack.len() - 2] == "simplelocation"
}

fn finish_element(stack: &[String], text_buf: &mut String, out: &mut LibraryXmlFields) {
    if is_library_name_path(stack) && out.name.is_none() {
        out.name = Some(std::mem::take(text_buf));
    } else if is_location_url_path(stack) {
        let val = std::mem::take(text_buf);
        if !val.trim().is_empty() {
            out.urls.push(val);
        }
    } else {
        text_buf.clear();
    }
}

/// Single-pass XML character/entity unescaper (never double-unescapes `&amp;lt;`).
fn unescape_xml(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with('#') => decode_numeric_entity(&entity[1..]),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn decode_numeric_entity(spec: &str) -> Option<char> {
    let code = if let Some(hex) = spec.strip_prefix(['x', 'X']) {
        u32::from_str_radix(hex, 16).ok()?
    } else {
        spec.parse::<u32>().ok()?
    };
    char::from_u32(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_windows_library_xml_with_known_folders_and_paths() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<libraryDescription xmlns="http://schemas.microsoft.com/windows/2009/library">
  <name>@windows.storage.dll,-34575</name>
  <searchConnectorDescriptionList>
    <searchConnectorDescription>
      <simpleLocation>
        <url>knownfolder:{FDD39AD0-238F-46AF-ADB4-6C85480369C7}</url>
      </simpleLocation>
    </searchConnectorDescription>
    <searchConnectorDescription>
      <simpleLocation>
        <url>file:///D:/Work/My%20Docs%20%26%20Specs</url>
      </simpleLocation>
    </searchConnectorDescription>
    <searchConnectorDescription>
      <simpleLocation>
        <url>E:\Design &amp; Print</url>
      </simpleLocation>
    </searchConnectorDescription>
  </searchConnectorDescriptionList>
</libraryDescription>"#;

        let parsed = parse_library_xml(xml, "Documents");
        assert_eq!(parsed.name, "Documents");
        assert_eq!(parsed.locations.len(), 3);
        assert_eq!(
            parsed.locations[0],
            LibraryLocation::KnownFolder("{FDD39AD0-238F-46AF-ADB4-6C85480369C7}".into())
        );
        if cfg!(windows) {
            assert_eq!(
                parsed.locations[1],
                LibraryLocation::FileSystem(PathBuf::from(r"D:\Work\My Docs & Specs"))
            );
            assert_eq!(
                parsed.locations[2],
                LibraryLocation::FileSystem(PathBuf::from(r"E:\Design & Print"))
            );
        }
    }

    #[test]
    fn resolves_utf16_library_file_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("Projects.library-ms");
        assert!(is_library_file(&lib));
        let xml = "<libraryDescription><name>My Projects</name><simpleLocation><url>knownfolder:{TEST}</url></simpleLocation></libraryDescription>";
        let mut utf16 = vec![0xFFu8, 0xFE];
        for u in xml.encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        std::fs::write(&lib, utf16).unwrap();

        let target = dir.path().join("alpha");
        let resolved = resolve_library(&lib, &|g| (g == "{TEST}").then(|| target.clone())).unwrap();
        assert_eq!(resolved.name, "My Projects");
        assert_eq!(resolved.folders, vec![target]);
    }

    #[test]
    fn xml_parser_handles_comments_self_closing_localhost_and_single_pass_entities() {
        let xml = r#"<?xml version="1.0"?>
<libraryDescription>
  <name>Design &amp;lt;v2&amp;gt;</name>
  <!-- <simpleLocation><url>C:\Ignored\Commented</url></simpleLocation> -->
  <otherSection><url>C:\Ignored\WrongParent</url></otherSection>
  <simpleLocation>
    <url/>
    <url>file://localhost/C:/Docs/Specs</url>
  </simpleLocation>
</libraryDescription>"#;
        let parsed = parse_library_xml(xml, "Fallback");
        assert_eq!(parsed.name, "Design &lt;v2&gt;");
        assert_eq!(parsed.locations.len(), 1);
        if cfg!(windows) {
            assert_eq!(
                parsed.locations[0],
                LibraryLocation::FileSystem(PathBuf::from(r"C:\Docs\Specs"))
            );
        } else {
            assert_eq!(
                parsed.locations[0],
                LibraryLocation::FileSystem(PathBuf::from("/C:/Docs/Specs"))
            );
        }
    }

    #[test]
    fn untrusted_library_skips_unc_targets_and_rejects_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("Downloaded.library-ms");
        let xml = r"<libraryDescription><simpleLocation><url>\\attacker.invalid\share</url></simpleLocation></libraryDescription>";
        std::fs::write(&lib, xml).unwrap();
        let resolved = resolve_library(&lib, &|_| None).unwrap();
        assert!(resolved.folders.is_empty());

        let huge = dir.path().join("Huge.library-ms");
        std::fs::write(&huge, vec![b' '; (MAX_LIBRARY_BYTES + 16) as usize]).unwrap();
        assert!(resolve_library(&huge, &|_| None).is_err());
    }
}
