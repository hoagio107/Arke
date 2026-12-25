// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Wire protocol and pure helpers shared between `arke_dialog.dll` and `arke.exe`.
//!
//! Messages travel over a local named pipe as a little-endian `u32` byte length followed by that
//! many bytes of UTF-8 JSON.

use std::io::{Read, Write};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Prefix of every named pipe created by `arke_dialog.dll` for a picker request.
pub const PICK_PIPE_PREFIX: &str = r"\\.\pipe\arke-pick-";

/// Wire protocol version exchanged between `arke_dialog.dll` and `arke.exe`.
///
/// If a mismatched `arke_dialog.dll` and `arke.exe` meet (for instance after a partial upgrade),
/// `arke.exe` closes the pipe immediately so the DLL falls back to Windows' native dialog.
pub const PROTOCOL_VERSION: u32 = 2;

/// Name of the per-app exclusion file read by the DLL and written by Arke's Settings.
pub const WINDOWS_APPS_FILE: &str = "dialog-windows-apps.txt";

/// Name of the sidecar file next to a staged copy of `arke_dialog.dll` pointing to `arke.exe`.
pub const EXE_SIDECAR_FILE: &str = "arke-exe.txt";

/// Maximum accepted wire payload (16 MiB).
const MAX_MSG_BYTES: usize = 16 << 20;

/// What kind of file dialog the calling application requested.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Open one or more files (or a folder when the app sets `folder_label`).
    #[default]
    Open,
    /// Save As dialog.
    Save,
    /// Folder picker (`FOS_PICKFOLDERS`).
    Folder,
}

/// One entry in the "Save as type" / file type filter list (e.g. `"Images"` / `"*.png;*.jpg"`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct Filter {
    /// Human-readable description shown in the dropdown.
    pub name: String,
    /// Semicolon-separated wildcard patterns (e.g. `"*.txt;*.md"`).
    pub spec: String,
}

/// One choice inside a COM `IFileDialogCustomize` combo box or radio button list.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct CustomOption {
    /// Control item identifier passed to `AddControlItem` / `SetSelectedControlItem`.
    pub id: u32,
    /// Display label (with `&` access-key markers stripped).
    pub label: String,
}

/// Interactive control kind added by an app via `IFileDialogCustomize`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CustomControlKind {
    /// Dropdown choice (`AddComboBox` / `AddRadioButtonList`), e.g. Notepad's Encoding selector.
    Select {
        /// Available options in insertion order.
        items: Vec<CustomOption>,
        /// Currently selected option id, if any.
        selected: Option<u32>,
    },
    /// Toggle checkbox (`AddCheckButton`), e.g. "Open as read-only".
    Check {
        /// Initial checked state.
        checked: bool,
    },
    /// Free-text input (`AddEditBox`), e.g. CorelDRAW Export's "Notes:" field.
    Edit {
        /// Current edit box text.
        text: String,
    },
    /// Split-button options attached to the primary Open button (`EnableOpenDropDown`).
    OpenDropDown {
        /// Available Open action options in insertion order.
        items: Vec<CustomOption>,
        /// Currently selected option id, if any.
        selected: Option<u32>,
    },
    /// Static informational label (`AddText`), shown when non-empty.
    Text,
}

/// Updated value of a custom control exchanged between `arke.exe` and `arke_dialog.dll`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum CustomValue {
    /// Selected option id (`Select` / `OpenDropDown`) or `0` / `1` (`Check`).
    Int(u32),
    /// Entered text (`Edit`).
    Text(String),
}

/// A value-bearing `IFileDialogCustomize` control forwarded to Arke's picker bar.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CustomControl {
    /// Control identifier passed to `AddComboBox` / `AddCheckButton` / `AddRadioButtonList`.
    pub id: u32,
    /// Human-readable label (from the control itself or its enclosing `StartVisualGroup`).
    pub label: String,
    /// Whether the control is enabled (interactive) or read-only.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Control kind and current state.
    pub kind: CustomControlKind,
}

/// What the COM proxy DLL asks `arke.exe` to display.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Wire protocol mirrors the distinct COM FILEOPENDIALOGOPTIONS flags"
)]
pub struct Request {
    /// Wire protocol version ([`PROTOCOL_VERSION`]); defaults to `0` when missing from older builds.
    #[serde(default)]
    pub protocol_version: u32,
    /// Open, Save, or Folder picker.
    pub mode: Mode,
    /// Several files may be picked (`FOS_ALLOWMULTISELECT`, Open mode).
    pub multi: bool,
    /// Custom window title set by the app (`SetTitle`).
    pub title: String,
    /// Custom primary button label set by the app (`SetOkButtonLabel`).
    pub ok_label: String,
    /// Starting folder resolved from `SetFolder`, `SetDefaultFolder`, or `GetFolder`.
    pub folder: Option<String>,
    /// Initial file name set by the app (`SetFileName` / `SetSaveAsItem`).
    pub file_name: String,
    /// File type filters (`SetFileTypes`).
    pub filters: Vec<Filter>,
    /// 1-based active filter index, matching the COM API.
    pub filter_index: u32,
    /// Default extension without a leading dot (e.g. `"txt"`), added on Save when omitted.
    pub default_ext: String,
    /// Ask before overwriting an existing file on Save (`FOS_OVERWRITEPROMPT`).
    pub overwrite_prompt: bool,
    /// Whether the chosen file must exist on Open (`FOS_FILEMUSTEXIST`).
    #[serde(default = "default_true")]
    pub file_must_exist: bool,
    /// Show hidden and system items (`FOS_FORCESHOWHIDDEN`).
    #[serde(default)]
    pub show_hidden: bool,
    /// Calling application's owner `HWND` as raw integer (picker stays owned by / above it).
    pub owner: isize,
    /// Calling application's executable name (e.g. `"chrome.exe"`), for title and per-app rules.
    pub app: String,
    /// In Open mode, non-empty when the app accepts a folder as an answer and renames the OK
    /// button while a folder is selected (e.g. `"Select Folder"`).
    #[serde(default)]
    pub folder_label: String,
    /// `Some(true)` when the app explicitly called `SetFolder` (or passed an absolute file name);
    /// `Some(false)` when `folder` was only a default/fallback and may yield to the remembered
    /// per-app folder.
    #[serde(default)]
    pub folder_from_app: Option<bool>,
    /// Value-bearing custom controls added via `IFileDialogCustomize` (`ComboBox`,
    /// `RadioButtonList`, `CheckButton`).
    #[serde(default)]
    pub controls: Vec<CustomControl>,
}

const fn default_true() -> bool {
    true
}

/// What `arke.exe` returns to `arke_dialog.dll` once the picker finishes.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct Response {
    /// `true` when the user confirmed a selection; `false` on cancel.
    pub ok: bool,
    /// Selected full file or folder path(s).
    pub paths: Vec<String>,
    /// 1-based selected filter index.
    pub filter_index: u32,
    /// `true` when the user chose "Use Windows' dialog for this app": the DLL immediately shows
    /// Windows' real `comdlg32.dll` dialog configured identically.
    #[serde(default)]
    pub windows: bool,
    /// Updated values for `Request::controls`: `Int(item_id)` for `Select` / `OpenDropDown`,
    /// `Int(0 | 1)` for `Check`, and `Text(s)` for `Edit`.
    #[serde(default)]
    pub control_values: Vec<(u32, CustomValue)>,
}

/// Live message sent by `arke.exe` to `arke_dialog.dll` over the picker pipe while open.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "msg", rename_all = "snake_case")]
pub enum ClientMsg {
    /// User selected a different file-type filter (1-based COM index).
    TypeChanged {
        /// 1-based active filter index.
        filter_index: u32,
    },
    /// User changed a custom control (`Select`, `OpenDropDown`, `Check`, or `Edit`).
    ControlChanged {
        /// Control identifier.
        id: u32,
        /// New control value.
        value: CustomValue,
    },
    /// User is opening a dropdown custom control (`OnControlActivating`).
    ControlActivating {
        /// Control identifier.
        id: u32,
    },
    /// Picker closed (confirmed, cancelled, or switched to Windows' dialog).
    Finish(Response),
}

/// Updated dialog state pushed from `arke_dialog.dll` to `arke.exe` after a host callback
/// (`OnTypeChange`, `OnItemSelected`, `OnCheckButtonToggled`, `OnControlActivating`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct DialogSync {
    /// Current visible custom controls and their updated options, values, and enabled state.
    #[serde(default)]
    pub controls: Vec<CustomControl>,
    /// Present only if the host callback explicitly changed the filename (`SetFileName`).
    #[serde(default)]
    pub file_name: Option<String>,
    /// Present only if the host callback explicitly changed the OK button label (`SetOkButtonLabel`).
    #[serde(default)]
    pub ok_label: Option<String>,
    /// Present only if the host callback explicitly changed the filter index (`SetFileTypeIndex`).
    #[serde(default)]
    pub filter_index: Option<u32>,
}

/// Follow-up message sent by `arke_dialog.dll` to `arke.exe` while the picker is open.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "msg", rename_all = "snake_case")]
pub enum ServerMsg {
    /// Updated dialog state after processing a [`ClientMsg`].
    Sync(DialogSync),
}

/// Whether `pipe` is a valid local picker pipe created by `arke_dialog.dll`.
///
/// Rejects remote UNC paths, path traversal (`..`), and arbitrary local files so `--pick` can
/// never be abused to open arbitrary paths or leak NTLM credentials to a remote host.
pub fn is_pick_pipe(pipe: &str) -> bool {
    pipe.len() > PICK_PIPE_PREFIX.len()
        && pipe.len() < 200
        && pipe
            .get(..PICK_PIPE_PREFIX.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PICK_PIPE_PREFIX))
        && pipe[PICK_PIPE_PREFIX.len()..]
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
}

/// Decides whether an app's Open dialog also accepts folders by comparing what the app names its
/// OK button when a folder vs. a file is selected.
pub fn folder_label_from(for_folder: &str, for_file: &str) -> String {
    let (folder, file) = (for_folder.trim(), for_file.trim());
    if folder.is_empty() || folder == file {
        String::new()
    } else {
        folder.to_owned()
    }
}

/// Path to `%LOCALAPPDATA%\Arke\dialog-windows-apps.txt` (or `ARKE_DIALOG_DIR` in tests).
pub fn windows_apps_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("ARKE_DIALOG_DIR") {
        return Some(PathBuf::from(dir).join(WINDOWS_APPS_FILE));
    }
    std::env::var_os("LOCALAPPDATA")
        .map(|base| PathBuf::from(base).join("Foldy").join(WINDOWS_APPS_FILE))
}

/// Whether `text` (contents of [`WINDOWS_APPS_FILE`]) lists executable name `exe`.
pub fn windows_app_listed(text: &str, exe: &str) -> bool {
    let exe = exe.trim();
    !exe.is_empty()
        && text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .any(|line| line.eq_ignore_ascii_case(exe))
}

/// Formats `apps` into the contents of [`WINDOWS_APPS_FILE`].
pub fn windows_apps_text(apps: &[String]) -> String {
    let mut out = String::from(
        "# Programs whose Open / Save dialogs stay Windows' own. Written by Arke Settings.\n",
    );
    for app in apps {
        let trimmed = app.trim();
        if !trimmed.is_empty() {
            out.push_str(trimmed);
            out.push('\n');
        }
    }
    out
}

/// Writes one length-prefixed JSON message.
pub fn write_msg<T: Serialize>(writer: &mut impl Write, msg: &T) -> std::io::Result<()> {
    let body = serde_json::to_vec(msg)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    let len = u32::try_from(body.len())
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(&body)?;
    writer.flush()
}

/// Reads one length-prefixed JSON message, rejecting oversized or malformed inputs without panic.
pub fn read_msg<T: for<'a> Deserialize<'a>>(reader: &mut impl Read) -> std::io::Result<T> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_MSG_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

/// Whether `name` matches any wildcard pattern in semicolon-separated `spec` (e.g. `"*.png;*.jpg"`).
pub fn matches(spec: &str, name: &str) -> bool {
    if spec.trim().is_empty() {
        return true;
    }
    let name = name.to_lowercase();
    spec.split(';')
        .map(|part| part.trim().to_lowercase())
        .filter(|part| !part.is_empty())
        .any(|pat| glob(&pat, &name))
}

fn glob(pattern: &str, text: &str) -> bool {
    if pattern == "*" || pattern == "*.*" {
        return true;
    }
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = text.chars().collect();
    let (mut pi, mut si, mut star, mut mark) = (0, 0, None, 0);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// First concrete extension of a filter spec (`"*.jpg;*.jpeg"` → `Some("jpg")`, `"*.*"` → `None`).
pub fn first_ext(spec: &str) -> Option<String> {
    spec.split(';').map(str::trim).find_map(|pat| {
        pat.strip_prefix("*.")
            .filter(|ext| !ext.is_empty() && !ext.contains(['*', '?']))
            .map(str::to_owned)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_dialog_pipes_are_accepted() {
        assert!(is_pick_pipe(
            r"\\.\pipe\arke-pick-1234-0-0123456789abcdef0123456789abcdef"
        ));
        assert!(!is_pick_pipe(r"\\host\share\x"));
        assert!(!is_pick_pipe(r"C:\Users\me\secret.txt"));
        assert!(!is_pick_pipe(r"\\.\pipe\arke-pick-..\x"));
        assert!(!is_pick_pipe(r"\\.\pipe\other"));
    }

    #[test]
    fn windows_dialog_list_matches_case_insensitively() {
        let text = windows_apps_text(&["MyApp.exe".into(), "other.exe".into()]);
        assert!(windows_app_listed(&text, "myapp.exe"));
        assert!(windows_app_listed(&text, "OTHER.EXE"));
        assert!(!windows_app_listed(&text, "notepad.exe"));
        assert!(!windows_app_listed(&text, ""));
        assert!(!windows_app_listed("# myapp.exe\n", "myapp.exe"));
    }

    #[test]
    fn folder_label_detects_dual_file_and_folder_pickers() {
        assert_eq!(folder_label_from("Select Folder", "Open"), "Select Folder");
        assert_eq!(folder_label_from(" Choose ", ""), "Choose");
        assert_eq!(folder_label_from("Open", "Open"), "");
        assert_eq!(folder_label_from("", ""), "");
        assert_eq!(folder_label_from("", "Open"), "");
    }

    #[test]
    fn round_trip_and_patterns() {
        let req = Request {
            protocol_version: PROTOCOL_VERSION,
            mode: Mode::Save,
            title: "Save".into(),
            filters: vec![Filter {
                name: "Text".into(),
                spec: "*.txt;*.md".into(),
            }],
            filter_index: 1,
            file_must_exist: false,
            ..Default::default()
        };
        let mut buf = Vec::new();
        write_msg(&mut buf, &req).unwrap();
        assert_eq!(read_msg::<Request>(&mut buf.as_slice()).unwrap(), req);

        assert!(matches("*.txt;*.md", "Notes.MD"));
        assert!(!matches("*.txt;*.md", "main.rs"));
        assert!(matches("*.*", "README"));
        assert!(matches("", "anything"));
        assert!(matches("report-??.pdf", "report-01.pdf"));
        assert!(!matches("report-??.pdf", "report-1.pdf"));
        assert_eq!(first_ext("*.jpg;*.jpeg"), Some("jpg".into()));
        assert_eq!(first_ext("*.*"), None);
    }

    #[test]
    fn live_sync_messages_and_all_control_kinds_round_trip() {
        let controls = vec![
            CustomControl {
                id: 1,
                label: "Compression type".into(),
                enabled: true,
                kind: CustomControlKind::Select {
                    items: vec![CustomOption {
                        id: 10,
                        label: "RLE Compression".into(),
                    }],
                    selected: Some(10),
                },
            },
            CustomControl {
                id: 2,
                label: "Selected only".into(),
                enabled: true,
                kind: CustomControlKind::Check { checked: true },
            },
            CustomControl {
                id: 3,
                label: "Notes:".into(),
                enabled: true,
                kind: CustomControlKind::Edit {
                    text: "draft".into(),
                },
            },
            CustomControl {
                id: 4,
                label: String::new(),
                enabled: true,
                kind: CustomControlKind::OpenDropDown {
                    items: vec![
                        CustomOption {
                            id: 1,
                            label: "Open".into(),
                        },
                        CustomOption {
                            id: 2,
                            label: "Open Read-Only".into(),
                        },
                    ],
                    selected: Some(2),
                },
            },
            CustomControl {
                id: 5,
                label: "Hint text".into(),
                enabled: true,
                kind: CustomControlKind::Text,
            },
        ];
        let sync = ServerMsg::Sync(DialogSync {
            controls,
            file_name: Some("export.png".into()),
            ok_label: Some("Export".into()),
            filter_index: Some(2),
        });
        let mut buf = Vec::new();
        write_msg(&mut buf, &sync).unwrap();
        assert_eq!(read_msg::<ServerMsg>(&mut buf.as_slice()).unwrap(), sync);

        let msgs = [
            ClientMsg::TypeChanged { filter_index: 3 },
            ClientMsg::ControlChanged {
                id: 3,
                value: CustomValue::Text("v2".into()),
            },
            ClientMsg::ControlActivating { id: 1 },
            ClientMsg::Finish(Response {
                ok: true,
                paths: vec![r"C:\out.psd".into()],
                filter_index: 3,
                windows: false,
                control_values: vec![
                    (1, CustomValue::Int(10)),
                    (2, CustomValue::Int(1)),
                    (3, CustomValue::Text("v2".into())),
                ],
            }),
        ];
        for msg in msgs {
            let mut frame = Vec::new();
            write_msg(&mut frame, &msg).unwrap();
            assert_eq!(read_msg::<ClientMsg>(&mut frame.as_slice()).unwrap(), msg);
        }
    }

    #[test]
    fn garbage_on_pipe_errors_without_panic() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..500 {
            let n = (next() % 64) as usize;
            let mut bytes: Vec<u8> = (0..n).map(|_| next() as u8).collect();
            if round % 3 == 0 && bytes.len() >= 4 {
                let len = (bytes.len() - 4) as u32;
                bytes[..4].copy_from_slice(&len.to_le_bytes());
            }
            let _ = read_msg::<Request>(&mut bytes.as_slice());
            let _ = read_msg::<Response>(&mut bytes.as_slice());
        }
        let huge = u32::MAX.to_le_bytes();
        assert!(read_msg::<Request>(&mut huge.as_slice()).is_err());
    }
}
