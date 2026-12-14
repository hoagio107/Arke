//! Atomic configuration persistence for `arke-shell` (`shell-config.json`).
//!
//! All mutating capabilities (`hide_windows_taskbar`, `enable_win_key`, `enable_desktop_cover`)
//! default to `false` so launching `arke-shell` for the first time in `Beside` mode is completely
//! non-invasive.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use arke_shellguard::paths;

/// Configuration filename inside the per-user shell directory.
pub(crate) const CONFIG_FILE_NAME: &str = "shell-config.json";
/// Hard byte cap when reading `shell-config.json` (256 KiB).
const MAX_CONFIG_BYTES: u64 = 256 * 1024;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Default bottom taskbar height in logical pixels (exact Windows 11 taskbar height).
pub(crate) const DEFAULT_TASKBAR_HEIGHT: i32 = 48;
/// Minimum allowed taskbar height in pixels.
pub(crate) const MIN_TASKBAR_HEIGHT: i32 = 36;
/// Maximum allowed taskbar height in pixels.
pub(crate) const MAX_TASKBAR_HEIGHT: i32 = 64;

/// A user-pinned application on the Windows 11-style bottom taskbar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PinnedApp {
    /// Stable identifier (lowercase normalized target path or AUMID).
    pub(crate) id: String,
    /// Display name shown in tooltips and accessibility labels.
    pub(crate) name: String,
    /// Executable path, `.lnk` path, or `shell:AppsFolder\...` AUMID.
    pub(crate) target: String,
    /// Optional command-line arguments.
    #[serde(default)]
    pub(crate) args: String,
}

/// Persistent preferences for `arke-shell`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool represents an independent user-facing shell feature toggle"
)]
pub(crate) struct ShellConfig {
    /// Hide Explorer's taskbar while `arke-shell` is active (requires live `arke-shellguard`).
    #[serde(default)]
    pub(crate) hide_windows_taskbar: bool,
    /// Height of the bottom taskbar strip in pixels (`36..=64`, default `44`).
    #[serde(default = "default_taskbar_height")]
    pub(crate) taskbar_height_px: i32,
    /// Host notification-area (system tray) icons on the taskbar.
    #[serde(default = "default_true")]
    pub(crate) enable_tray_host: bool,
    /// Intercept standalone `Win` tap in `Beside` mode to open Arke's App Launcher.
    #[serde(default)]
    pub(crate) enable_win_key: bool,
    /// Render Arke's borderless per-monitor Desktop Cover and icon grid (Milestone S2).
    #[serde(default)]
    pub(crate) enable_desktop_cover: bool,
    /// Applications pinned to the bottom taskbar in user-defined order.
    #[serde(default)]
    pub(crate) pinned_apps: Vec<PinnedApp>,
    /// Custom display order of system tray icon keys.
    #[serde(default)]
    pub(crate) tray_order: Vec<String>,
    /// Tray icon keys tucked into the `^` overflow popover.
    #[serde(default)]
    pub(crate) hidden_tray_ids: BTreeSet<String>,
}

const fn default_taskbar_height() -> i32 {
    DEFAULT_TASKBAR_HEIGHT
}

const fn default_true() -> bool {
    true
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            hide_windows_taskbar: false,
            taskbar_height_px: DEFAULT_TASKBAR_HEIGHT,
            enable_tray_host: true,
            enable_win_key: false,
            enable_desktop_cover: false,
            pinned_apps: Vec::new(),
            tray_order: Vec::new(),
            hidden_tray_ids: BTreeSet::new(),
        }
    }
}

impl ShellConfig {
    /// Clamps numeric fields into safe operating ranges.
    pub(crate) fn sanitize(&mut self) {
        self.taskbar_height_px = self
            .taskbar_height_px
            .clamp(MIN_TASKBAR_HEIGHT, MAX_TASKBAR_HEIGHT);
    }
}

/// Resolves the path to `shell-config.json`.
#[must_use]
pub(crate) fn config_path() -> Option<PathBuf> {
    paths::state_dir().map(|d| d.join(CONFIG_FILE_NAME))
}

/// Loads `shell-config.json`, returning defaults when absent or unreadable.
#[must_use]
pub(crate) fn load_from(path: &Path) -> ShellConfig {
    use std::io::Read as _;
    let Ok(file) = std::fs::File::open(path) else {
        return ShellConfig::default();
    };
    let mut raw = Vec::new();
    if file
        .take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut raw)
        .is_err()
    {
        return ShellConfig::default();
    }
    if raw.len() as u64 > MAX_CONFIG_BYTES {
        return ShellConfig::default();
    }
    let mut cfg: ShellConfig = serde_json::from_slice(&raw).unwrap_or_default();
    cfg.sanitize();
    cfg
}

/// Atomically writes `shell-config.json` via a unique sibling temp file and rename.
pub(crate) fn save_to(path: &Path, cfg: &ShellConfig) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut sanitized = cfg.clone();
    sanitized.sanitize();
    let bytes = serde_json::to_vec_pretty(&sanitized)
        .map_err(|err| io::Error::other(format!("serialize shell-config: {err}")))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".shell-config.{}-{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, &bytes)?;
    if let Err(first_err) = std::fs::rename(&tmp, path) {
        if path.exists()
            && std::fs::remove_file(path).is_ok()
            && std::fs::rename(&tmp, path).is_ok()
        {
            return Ok(());
        }
        let _ = std::fs::remove_file(&tmp);
        return Err(first_err);
    }
    Ok(())
}

/// Loads the user's `shell-config.json` from the default shell directory.
#[must_use]
pub(crate) fn load() -> ShellConfig {
    config_path().map_or_else(ShellConfig::default, |p| load_from(&p))
}

/// Saves the user's `shell-config.json` to the default shell directory.
pub(crate) fn save(cfg: &ShellConfig) -> io::Result<()> {
    let Some(path) = config_path() else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "could not determine Arke shell config directory",
        ));
    };
    save_to(&path, cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_round_trips_and_clamps_height() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONFIG_FILE_NAME);
        assert_eq!(load_from(&path), ShellConfig::default());

        let mut cfg = ShellConfig {
            hide_windows_taskbar: true,
            taskbar_height_px: 999,
            enable_win_key: true,
            pinned_apps: vec![PinnedApp {
                id: "arke".to_owned(),
                name: "Arke".to_owned(),
                target: r"C:\Arke\arke.exe".to_owned(),
                args: String::new(),
            }],
            ..ShellConfig::default()
        };
        save_to(&path, &cfg).unwrap();
        let loaded = load_from(&path);
        cfg.sanitize();
        assert_eq!(loaded, cfg);
        assert_eq!(loaded.taskbar_height_px, MAX_TASKBAR_HEIGHT);
    }
}
