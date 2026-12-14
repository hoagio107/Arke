//! Notification-area (system tray) host for Arke Shell.
//!
//! - [`model`]: pure tray state table, monotonic `attach_seq`-prefixed icon keys, and pinned vs
//!   overflow partitioning.
//! - [`host`]: dedicated background Win32 message-window thread handling `WM_COPYDATA`
//!   (`NIM_ADD`/`MODIFY`/`DELETE`/`SETVERSION`), broadcasting `TaskbarCreated` in `Shell` mode,
//!   converting `HICON`→RGBA off the UI thread, and verifying `(owner_hwnd, owner_pid)` on click.

pub(crate) mod host;
pub(crate) mod model;
