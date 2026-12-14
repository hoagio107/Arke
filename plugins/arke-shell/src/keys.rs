//! Keyboard interception layer for Arke Shell.
//!
//! Splits cleanly into:
//! - [`machine`]: pure `Copy` zero-allocation state machine deciding when to toggle the App
//!   Launcher or trigger shell shortcuts without breaking `Win+<key>` chords in `Beside` mode.
//! - [`hook`]: lock-free, zero-allocation `WH_KEYBOARD_LL` hook thread verified by a source-scan
//!   unit test.

pub(crate) mod hook;
pub(crate) mod machine;
