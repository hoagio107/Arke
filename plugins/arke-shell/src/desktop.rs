//! Per-monitor Desktop Cover and interactive desktop icon grid for Arke Shell (Milestone S2).
//!
//! - [`cover`]: borderless `height - 1` px cover window pinned right above `Progman`/`WorkerW`
//!   (or `HWND_BOTTOM` in `Shell` mode) with `WM_WINDOWPOSCHANGING` / `WM_GETMINMAXINFO` /
//!   `WM_NCCALCSIZE` locking and `arke.DesktopCover` property tagging.
//! - [`wallpaper`]: off-UI-thread wallpaper loader with bounded `image::Limits` and BGRA
//!   conversion for GPUI.
//! - [`grid`]: pure column-major icon grid layout, collision snapping, marquee hit-testing, and
//!   atomic `desktop-layout.json` persistence.
//! - [`items`]: User + Public Desktop enumerator, virtual `This PC` / `Recycle Bin`, and
//!   background file actions.
//! - [`view`]: GPUI Desktop surface with wallpaper, icons, drag-to-cell, marquee selection, `F2`
//!   inline rename, and right-click context menu.

pub(crate) mod cover;
pub(crate) mod grid;
pub(crate) mod items;
pub(crate) mod view;
pub(crate) mod wallpaper;
