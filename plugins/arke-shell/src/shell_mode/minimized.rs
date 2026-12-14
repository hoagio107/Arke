//! Session-scoped `SPI_SETMINIMIZEDMETRICS` (`ARW_HIDE`) guard for Explorer-less `Shell` mode.
//!
//! Without `explorer.exe`, Windows defaults to parking minimized windows as tiny legacy title bars
//! at the bottom-left of the screen unless `MINIMIZEDMETRICS.iArrange` has `ARW_HIDE` (`0x0008`)
//! set. This guard records the prior `iArrange` in `shell-state.json` BEFORE changing it (without
//! `SPIF_UPDATEINIFILE`) and restores it cleanly on `Drop`.

use arke_shellguard::statefile::ShellStateFile;

/// Win32 `ARW_HIDE` flag (`MINIMIZEDMETRICS.iArrange`).
pub(crate) const ARW_HIDE: i32 = 0x0008;

/// Computes the target `iArrange` bitmask with `ARW_HIDE` enabled, returning `Some(new_arrange)`
/// only when it actually differs from `current`.
#[must_use]
pub(crate) const fn desired_arrange(current: i32) -> Option<i32> {
    let next = current | ARW_HIDE;
    if next == current { None } else { Some(next) }
}

/// Records `current` into `state.minimized_before` if not already recorded.
pub(crate) fn record_before(state: &mut ShellStateFile, current: i32) {
    if state.minimized_before.is_none() {
        state.minimized_before = Some(current);
        state.pending_restore = true;
    }
}

/// RAII guard holding an active in-session `ARW_HIDE` override when running in `Shell` mode.
pub(crate) struct MinimizedMetricsGuard {
    previous: Option<i32>,
}

impl MinimizedMetricsGuard {
    /// Activates `ARW_HIDE` (in-session only, no `SPIF_UPDATEINIFILE`), persisting the prior value
    /// in `shell-state.json` first so `arke-shellguard` restores it even on a hard crash.
    #[must_use]
    pub(crate) fn activate() -> Self {
        #[cfg(windows)]
        {
            use arke_shellguard::paths;
            use arke_shellguard::statefile;
            use arke_shellguard::win::taskbar;

            let Some(current) = taskbar::get_minimized_arrange() else {
                return Self { previous: None };
            };
            let Some(target) = desired_arrange(current) else {
                return Self { previous: None };
            };
            if let Some(path) = paths::state_file_path() {
                let mut state = statefile::load(&path).unwrap_or_default();
                record_before(&mut state, current);
                let _ = statefile::save(&path, &state);
            }
            if taskbar::set_minimized_arrange(target).is_ok() {
                Self {
                    previous: Some(current),
                }
            } else {
                Self { previous: None }
            }
        }
        #[cfg(not(windows))]
        {
            Self { previous: None }
        }
    }
}

impl Drop for MinimizedMetricsGuard {
    fn drop(&mut self) {
        if let Some(prev) = self.previous.take() {
            #[cfg(windows)]
            {
                let _ = arke_shellguard::win::taskbar::set_minimized_arrange(prev);
            }
            #[cfg(not(windows))]
            {
                let _ = prev;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_arw_hide_only_when_missing_and_records_prior_state() {
        assert_eq!(desired_arrange(0), Some(ARW_HIDE));
        assert_eq!(desired_arrange(ARW_HIDE), None);

        let mut state = ShellStateFile::default();
        record_before(&mut state, 1);
        assert_eq!(state.minimized_before, Some(1));
        assert!(state.pending_restore);

        // Subsequent call preserves original value.
        record_before(&mut state, 9);
        assert_eq!(state.minimized_before, Some(1));
    }
}
