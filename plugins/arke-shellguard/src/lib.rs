//! `arke-shellguard`: lightweight crash-safe Windows Shell watchdog and taskbar/work-area safety
//! net for Arke Shell.
//!
//! Designed with zero GPU or UI framework dependencies so a graphics driver reset, GPUI panic, or
//! user-initiated End Task on `arke-shell.exe` can never leave the user without a working desktop
//! or taskbar.
//!
//! Every safety rule lives in pure, platform-independent modules (`machine`, `tbmodel`, `tbwork`,
//! `tbctl`, `statefile`, `runner`) tested against fake OS worlds; real Win32 calls are strictly
//! isolated in [`win`].

#![cfg_attr(
    test,
    expect(clippy::unwrap_used, reason = "a failing test should stop right there")
)]

pub mod beside;
pub mod machine;
pub mod paths;
pub mod runner;
pub mod statefile;
pub mod sys;
pub mod tbctl;
pub mod tbmodel;
pub mod tbwork;
pub mod win;
