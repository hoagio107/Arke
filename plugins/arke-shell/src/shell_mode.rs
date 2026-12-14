//! Explorer-less `Shell` mode subsystems (Milestone S3).
//!
//! Covers every operational gap documented in RustyFiles' `shell-gaps.md` when `explorer.exe` is
//! not running:
//! - [`minimized`]: sets `SPI_SETMINIMIZEDMETRICS` (`ARW_HIDE`, session-only) to prevent legacy
//!   floating minimized title bars at the bottom-left edge of the desktop.
//! - [`switcher`]: lightweight GPUI `Alt+Tab` window switcher.
//! - [`run_dialog`]: `Win+R` Run command dialog.
//! - [`snip`]: `Win+Shift+S` screen-capture crop overlay copying `CF_DIB` to clipboard.
//! - [`switch_ui`]: opt-in per-user `HKCU\...\Winlogon\Shell` switch gated by a live
//!   `arke-shellguard --dry-run` check and a 15-second auto-reverting confirmation countdown.

pub(crate) mod minimized;
pub(crate) mod run_dialog;
pub(crate) mod snip;
pub(crate) mod switch_ui;
pub(crate) mod switcher;
