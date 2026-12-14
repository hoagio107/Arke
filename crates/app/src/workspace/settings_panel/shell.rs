//! Thin Settings › Integration row for launching or restoring the optional standalone
//! `arke-shell` / `arke-shellguard` companion binaries.
//!
//! Zero filesystem or process calls happen during `render()`: binary discovery and launching run
//! exclusively on a background thread when the user clicks a button.

use std::path::PathBuf;

use gpui::{AnyElement, ClickEvent, Context, div, prelude::*};
use rust_i18n::t;

use super::rows::card;
use super::{Page, SettingsPanel};
use crate::assets::Icon;
use crate::components::{Button, ButtonVariant};
use crate::theme;

#[cfg(windows)]
fn find_companion(name: &str) -> Option<PathBuf> {
    if let Ok(cur) = std::env::current_exe()
        && let Some(dir) = cur.parent()
    {
        let sibling = dir.join(name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let in_plugins = PathBuf::from(appdata)
            .join("Arke")
            .join("plugins")
            .join(name);
        if in_plugins.is_file() {
            return Some(in_plugins);
        }
    }
    None
}

#[cfg(not(windows))]
fn find_companion(_name: &str) -> Option<PathBuf> {
    None
}

fn launch_companion(name: &'static str, args: &'static [&'static str]) {
    crate::explorer::spawn_thread("arke-shell-launch", move || {
        let Some(exe) = find_companion(name) else {
            log::info!("arke-shell: companion binary `{name}` not installed");
            return;
        };
        let mut cmd = std::process::Command::new(&exe);
        cmd.args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Err(err) = cmd.spawn() {
            log::warn!("arke-shell: failed to start `{}`: {err}", exe.display());
        }
    });
}

/// Settings › Integration › Programs card for the optional Arke Shell companion.
pub(super) fn arke_shell_row(_p: &Page<'_>, _: &mut Context<SettingsPanel>) -> AnyElement {
    let controls = div()
        .flex()
        .items_center()
        .gap(theme::s_8())
        .child(
            Button::new("arke-shell-launch", t!("arke_shell.launch").to_string())
                .in_row()
                .key_stop()
                .on_click(|_: &ClickEvent, _, _| {
                    launch_companion("arke-shell.exe", &[]);
                }),
        )
        .child(
            Button::new("arke-shell-restore", t!("arke_shell.restore").to_string())
                .variant(ButtonVariant::Subtle)
                .in_row()
                .key_stop()
                .on_click(|_: &ClickEvent, _, _| {
                    launch_companion("arke-shellguard.exe", &["--restore"]);
                }),
        )
        .into_any_element();

    card(
        Icon::WindowStart,
        t!("arke_shell.title"),
        Some(t!("arke_shell.desc")),
        controls,
    )
}
