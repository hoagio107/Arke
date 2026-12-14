//! Windows 11-style full-width bottom Taskbar for Arke Shell.
//!
//! - [`model`]: pure pinned + running window merging, active indicator state, and pin/unpin logic.
//! - [`windows`]: background Win32 window enumeration, `SetWinEventHook` live feed, icon
//!   extraction off the UI thread, and bottom-strip window positioning.
//! - [`control_centre`]: CoreAudio master volume/mute, battery/AC status, ejectable drives via
//!   `arke-platform`, and local clock/calendar grid model.
//! - [`view`]: clean Windows 11 bottom taskbar GPUI view (Start, Arke Files, centered app icons,
//!   system tray + overflow, Control Centre flyout, Clock/Calendar flyout, Show Desktop sliver).

pub(crate) mod control_centre;
pub(crate) mod model;
pub(crate) mod pins;
pub(crate) mod view;
pub(crate) mod windows;
