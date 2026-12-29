// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Out-of-process watcher for legacy Windows file/folder dialogs that bypass COM `IFileDialog`:
//! - Pre-Vista `GetOpenFileNameW` / `GetSaveFileNameW` (`OldDialog`)
//! - `SHBrowseForFolderW` (`TreeDialog`, the folder-tree picker used by installers and older apps)
//!
//! No DLL injection is used: Windows notifies Foldy via an out-of-context `SetWinEventHook`
//! (`EVENT_OBJECT_SHOW` on `#32770` dialogs), Foldy opens its own picker window, and writes the
//! accepted path back into the native dialog's edit control.

use std::path::PathBuf;

/// Kind of legacy Windows dialog intercepted by the watcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyDialogKind {
    /// Pre-Vista Open file dialog (`GetOpenFileNameW`).
    OldOpen,
    /// Pre-Vista Save As file dialog (`GetSaveFileNameW`).
    OldSave,
    /// Folder tree dialog (`SHBrowseForFolderW`).
    BrowseFolder,
}

/// Request sent from the platform watcher thread to `arke-app` to show Foldy's picker UI.
#[derive(Debug)]
pub struct LegacyDialogAsk {
    /// Which kind of legacy Windows dialog was intercepted.
    pub kind: LegacyDialogKind,
    /// Calling application's owner `HWND` (or the legacy dialog's owner).
    pub owner: isize,
    /// Calling process executable basename (e.g. `"setup.exe"`).
    pub app_name: String,
    /// Dialog window title read from the native dialog.
    pub title: String,
    /// OK button label read from the native dialog (stripped of `&` access mnemonics).
    pub ok_label: String,
    /// Initial file/folder text read from the native dialog's edit box.
    pub initial_name: String,
    /// Initial directory if detectable from the native dialog.
    pub initial_dir: Option<PathBuf>,
    /// File-type filters parsed from the legacy dialog's combobox (`(label, wildcard_spec)`).
    pub filters: Vec<(String, String)>,
    /// 1-based selected filter index.
    pub filter_index: u32,
    /// Channel back to the watcher thread with the user's answer.
    pub reply: flume::Sender<LegacyDialogReply>,
}

/// Answer sent by Foldy's picker window back to the legacy dialog watcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LegacyDialogReply {
    /// User accepted one or more paths (and optional 1-based filter index).
    Picked {
        /// Selected file or folder paths.
        paths: Vec<PathBuf>,
        /// 1-based active filter index.
        filter_index: u32,
    },
    /// User cancelled the picker.
    Cancel,
    /// User asked to fall back to Windows' native dialog for this app.
    Fallback,
}

/// Starts or stops the background legacy dialog watcher.
///
/// Only active on Windows; no-op on other platforms.
pub fn set_enabled(
    enabled: bool,
    excluded_apps_path: Option<PathBuf>,
    on_ask: flume::Sender<LegacyDialogAsk>,
) {
    #[cfg(windows)]
    crate::windows::legacy_dialog::set_enabled(enabled, excluded_apps_path, on_ask);
    #[cfg(not(windows))]
    {
        let _ = (enabled, excluded_apps_path, on_ask);
    }
}

/// Stops the legacy dialog watcher cleanly (called on app shutdown).
pub fn stop() {
    #[cfg(windows)]
    crate::windows::legacy_dialog::stop();
}

/// Strips Win32 `&` accelerator markers (`"&Save"` -> `"Save"`, `"A && B"` -> `"A & B"`).
#[must_use]
pub fn strip_mnemonic(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '&' {
            if chars.peek() == Some(&'&') {
                out.push('&');
                let _ = chars.next();
            }
        } else {
            out.push(c);
        }
    }
    out.trim().to_owned()
}

/// Extracts `(display_label, wildcard_spec)` from a legacy `comdlg32` filter combobox item such as
/// `"PNG Images (*.png;*.apng)"` or `"All Files (*.*)"`.
#[must_use]
pub fn parse_legacy_filter_label(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    if let Some(open) = trimmed.rfind('(')
        && let Some(close) = trimmed[open..].rfind(')')
    {
        let inside = trimmed[open + 1..open + close].trim();
        let parts: Vec<&str> = inside
            .split([';', ',', ' '])
            .map(str::trim)
            .filter(|p| p.starts_with("*."))
            .collect();
        if !parts.is_empty() {
            return (trimmed.to_owned(), parts.join(";"));
        }
    }
    (trimmed.to_owned(), "*.*".to_owned())
}

/// Infers whether a pre-Vista `comdlg32` dialog is Save As vs Open from its OK button and title.
#[must_use]
pub fn infer_legacy_mode(title: &str, ok_label: &str) -> LegacyDialogKind {
    const SAVE_WORDS: &[&str] = &[
        "save",
        "export",
        "l\u{01B0}u",
        "xu\u{1EA5}t",
        "speichern",
        "exportieren",
        "guardar",
        "enregistrer",
        "salvar",
        // CJK/Cyrillic/Korean/Thai OS Save/Export button labels (matched against native Win32 dialogs).
        "\u{4FDD}\u{5B58}",
        "\u{5132}\u{5B58}",
        "\u{30A8}\u{30AF}\u{30B9}\u{30DD}\u{30FC}\u{30C8}",
        "\u{0441}\u{043E}\u{0445}\u{0440}\u{0430}\u{043D}\u{0438}\u{0442}\u{044C}",
        "\u{C800}\u{C7A5}",
        "\u{0E1A}\u{0E31}\u{0E19}\u{0E17}\u{0E36}\u{0E01}",
    ];
    let ok = strip_mnemonic(ok_label).to_ascii_lowercase();
    let title_l = title.trim().to_ascii_lowercase();
    if SAVE_WORDS.iter().any(|w| ok.contains(w)) || SAVE_WORDS.iter().any(|w| title_l.contains(w)) {
        LegacyDialogKind::OldSave
    } else {
        LegacyDialogKind::OldOpen
    }
}

/// Formats one or more accepted paths for a legacy `OldDialog` filename edit control.
#[must_use]
pub fn format_old_dialog_paths(paths: &[PathBuf]) -> String {
    match paths {
        [] => String::new(),
        [one] => one.to_string_lossy().into_owned(),
        many => many
            .iter()
            .take(32)
            .map(|p| format!("\"{}\"", p.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// Whether `app_name` (case-insensitive exe basename) appears in `list_text`.
#[must_use]
pub fn app_is_excluded(app_name: &str, list_text: &str) -> bool {
    let needle = app_name.trim();
    if needle.is_empty() {
        return false;
    }
    list_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .any(|entry| entry.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_legacy_filter_labels_with_and_without_wildcards() {
        assert_eq!(
            parse_legacy_filter_label("PNG Images (*.png;*.apng)"),
            ("PNG Images (*.png;*.apng)".into(), "*.png;*.apng".into())
        );
        assert_eq!(
            parse_legacy_filter_label("All Files (*.*)"),
            ("All Files (*.*)".into(), "*.*".into())
        );
        assert_eq!(
            parse_legacy_filter_label("Custom Documents"),
            ("Custom Documents".into(), "*.*".into())
        );
    }

    #[test]
    fn infers_save_and_open_modes_from_labels() {
        assert_eq!(
            infer_legacy_mode("Save As", "&Save"),
            LegacyDialogKind::OldSave
        );
        assert_eq!(
            infer_legacy_mode("Export Artwork", "&Export"),
            LegacyDialogKind::OldSave
        );
        assert_eq!(
            infer_legacy_mode("Open File", "&Open"),
            LegacyDialogKind::OldOpen
        );
        assert_eq!(
            infer_legacy_mode("Mở tệp", "&Mở"),
            LegacyDialogKind::OldOpen
        );
        assert_eq!(
            infer_legacy_mode("Lưu tệp", "&Lưu"),
            LegacyDialogKind::OldSave
        );
    }

    #[test]
    fn strips_win32_mnemonics_preserving_escaped_ampersands() {
        assert_eq!(strip_mnemonic("&Save"), "Save");
        assert_eq!(strip_mnemonic("Open && &Edit"), "Open & Edit");
    }

    #[test]
    fn formats_single_and_multiple_paths_for_old_dialog() {
        assert_eq!(
            format_old_dialog_paths(&[PathBuf::from(r"C:\Temp\a.txt")]),
            r"C:\Temp\a.txt"
        );
        assert_eq!(
            format_old_dialog_paths(&[
                PathBuf::from(r"C:\Temp\a.txt"),
                PathBuf::from(r"C:\Temp\b.txt"),
            ]),
            "\"C:\\Temp\\a.txt\" \"C:\\Temp\\b.txt\""
        );
    }

    #[test]
    fn checks_excluded_apps_case_insensitively() {
        let list = "# comment\nphotoshop.exe\nCorelDRW.exe\n";
        assert!(app_is_excluded("Photoshop.exe", list));
        assert!(app_is_excluded("coreldrw.exe", list));
        assert!(!app_is_excluded("notepad.exe", list));
    }
}
