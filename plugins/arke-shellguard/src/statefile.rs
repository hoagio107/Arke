//! Crash-safe atomic persistence for `shell-state.json`, shared between `arke-shell` and
//! `arke-shellguard`.
//!
//! Written **before** hiding any Explorer taskbar or modifying work areas / minimized metrics so
//! even an instant power loss or `TerminateProcess` leaves an exact restoration record on disk.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::machine::Millis;
use crate::tbmodel::TaskbarRecord;
use crate::tbwork::MonitorWorkArea;

/// Current on-disk schema version for `shell-state.json`.
pub const STATE_SCHEMA: u32 = 1;
/// Hard byte cap when reading `shell-state.json` (256 KiB).
const MAX_STATE_BYTES: u64 = 256 * 1024;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Persisted shell-safety state on disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellStateFile {
    /// Schema version (must equal [`STATE_SCHEMA`]; newer schemas are refused safely).
    pub schema: u32,
    /// PID of the `arke-shell` host that wrote this state (`0` when idle/restored).
    #[serde(default)]
    pub host_pid: u32,
    /// Creation timestamp (100-ns ticks) of the `arke-shell` host process.
    #[serde(default)]
    pub host_start_time_100ns: u64,
    /// Unix timestamp (ms) of the last write.
    #[serde(default)]
    pub updated_ms: Millis,
    /// Whether any taskbar / work-area / minimized-metrics mutation awaits restoration.
    #[serde(default)]
    pub pending_restore: bool,
    /// Explorer taskbar windows hidden by Arke Shell.
    #[serde(default)]
    pub hidden_taskbars: Vec<TaskbarRecord>,
    /// Original monitor work areas recorded before Arke claimed the bottom strip.
    #[serde(default)]
    pub original_work_areas: Vec<MonitorWorkArea>,
    /// Explorer taskbar `ABM_GETSTATE` bitmask recorded before Arke enabled auto-hide, if changed.
    #[serde(default)]
    pub autohide_before: Option<u32>,
    /// `MINIMIZEDMETRICS.iArrange` value recorded before setting `ARW_HIDE` in Shell mode.
    #[serde(default)]
    pub minimized_before: Option<i32>,
    /// Recent crash timestamps persisted across watchdog restarts.
    #[serde(default)]
    pub crash_timestamps_ms: Vec<Millis>,
}

impl Default for ShellStateFile {
    fn default() -> Self {
        Self {
            schema: STATE_SCHEMA,
            host_pid: 0,
            host_start_time_100ns: 0,
            updated_ms: 0,
            pending_restore: false,
            hidden_taskbars: Vec::new(),
            original_work_areas: Vec::new(),
            autohide_before: None,
            minimized_before: None,
            crash_timestamps_ms: Vec::new(),
        }
    }
}

/// Reads `shell-state.json` from `path`.
///
/// Returns `Ok(ShellStateFile::default())` when the file does not exist.
/// Returns `Err(InvalidData)` if the file exceeds [`MAX_STATE_BYTES`] or carries a newer schema
/// version so an older binary never clobbers newer safety state.
pub fn load(path: &Path) -> io::Result<ShellStateFile> {
    use std::io::Read as _;
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(ShellStateFile::default()),
        Err(err) => return Err(err),
    };
    let mut raw = Vec::new();
    file.take(MAX_STATE_BYTES + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_STATE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "shell-state.json exceeds maximum size",
        ));
    }
    let parsed: ShellStateFile = serde_json::from_slice(&raw)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
    if parsed.schema > STATE_SCHEMA {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "shell-state.json schema {} is newer than supported schema {STATE_SCHEMA}",
                parsed.schema
            ),
        ));
    }
    Ok(parsed)
}

/// Atomically writes `state` to `path` via a unique sibling temp file and rename.
pub fn save(path: &Path, state: &ShellStateFile) -> io::Result<()> {
    if state.schema > STATE_SCHEMA {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to write unsupported shell-state schema",
        ));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|err| io::Error::other(format!("serialize shell-state: {err}")))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".shell-state.{}-{seq}.tmp", std::process::id()));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_state_and_rejects_newer_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shell-state.json");
        assert_eq!(load(&path).unwrap(), ShellStateFile::default());

        let state = ShellStateFile {
            schema: STATE_SCHEMA,
            host_pid: 9001,
            host_start_time_100ns: 12345,
            updated_ms: 999_000,
            pending_restore: true,
            hidden_taskbars: vec![TaskbarRecord {
                hwnd: 0x42,
                class: "Shell_TrayWnd".to_owned(),
                pid: 100,
                start_time_100ns: 555,
            }],
            original_work_areas: Vec::new(),
            autohide_before: Some(0),
            minimized_before: Some(0),
            crash_timestamps_ms: vec![100, 200],
        };
        save(&path, &state).unwrap();
        assert_eq!(load(&path).unwrap(), state);

        std::fs::write(&path, r#"{"schema": 99}"#).unwrap();
        assert!(load(&path).is_err());
    }
}
