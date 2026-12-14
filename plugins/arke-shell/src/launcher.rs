//! Start Menu / App Launcher indexer, 2-tier launcher (direct `.lnk`/`.exe` + 600 ms timeout
//! `IApplicationActivationManager`), and keyboard-navigable GPUI popup.

pub(crate) mod index;
pub(crate) mod launch;
pub(crate) mod view;
