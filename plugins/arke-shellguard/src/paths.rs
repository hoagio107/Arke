//! State and executable path resolution for `arke-shellguard` and `arke-shell`.

use std::path::{Path, PathBuf};

/// Environment variable overriding the shell state folder (used in isolated tests and dry runs).
pub const SHELL_DIR_ENV: &str = "ARKE_SHELL_DIR";

/// Persisted crash-safe state filename shared between `arke-shell` and `arke-shellguard`.
pub const STATE_FILE_NAME: &str = "shell-state.json";

/// Executable filename of the Arke Shell host companion binary.
#[cfg(windows)]
pub const SHELL_EXE_NAME: &str = "arke-shell.exe";
/// Executable filename of the Arke Shell host companion binary on non-Windows platforms.
#[cfg(not(windows))]
pub const SHELL_EXE_NAME: &str = "arke-shell";

/// Executable filename of the shell watchdog binary.
#[cfg(windows)]
pub const GUARD_EXE_NAME: &str = "arke-shellguard.exe";
/// Executable filename of the shell watchdog binary on non-Windows platforms.
#[cfg(not(windows))]
pub const GUARD_EXE_NAME: &str = "arke-shellguard";

/// Returns the per-user directory holding `shell-state.json` and Arke Shell runtime files.
#[must_use]
pub fn state_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(SHELL_DIR_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(|base| PathBuf::from(base).join("Arke").join("shell"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .map(|base| PathBuf::from(base).join("arke").join("shell"))
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|home| {
                        PathBuf::from(home)
                            .join(".local")
                            .join("state")
                            .join("arke")
                            .join("shell")
                    })
            })
    }
}

/// Returns the full path to `shell-state.json`.
#[must_use]
pub fn state_file_path() -> Option<PathBuf> {
    state_dir().map(|dir| dir.join(STATE_FILE_NAME))
}

/// Resolves a sibling binary (`name`) sitting beside the current executable.
#[must_use]
pub fn sibling_exe(name: &str) -> Option<PathBuf> {
    let cur = std::env::current_exe().ok()?;
    let dir = cur.parent()?;
    let candidate = dir.join(name);
    candidate.is_file().then_some(candidate)
}

/// Resolves `name` next to `anchor_exe`.
#[must_use]
pub fn sibling_of(anchor_exe: &Path, name: &str) -> Option<PathBuf> {
    let dir = anchor_exe.parent()?;
    let candidate = dir.join(name);
    candidate.is_file().then_some(candidate)
}
