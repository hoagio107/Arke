//! Opt-in per-user `HKCU\Software\Microsoft\Windows NT\CurrentVersion\Winlogon\Shell` switch
//! modal with mandatory `arke-shellguard --dry-run` pre-flight check, honest disclosure of Windows
//! 11 / UIPI trade-offs, and a 15-second auto-reverting confirmation countdown.

use std::time::Duration;

use arke_shellguard::paths::{self, GUARD_EXE_NAME};
use arke_ui::components::{Button, ButtonSize, ButtonVariant};
use arke_ui::theme::{self, UiFont as _};
use gpui::{ClickEvent, Context, FocusHandle, Focusable, KeyDownEvent, Window, div, prelude::*};

use crate::launcher::view::CloseCallback;

/// Countdown duration in seconds before an unconfirmed `Winlogon\Shell` change reverts automatically.
pub(crate) const CONFIRM_SECONDS: u8 = 15;

/// Pure state machine governing the 15-second safe shell-switch confirmation flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SwitchPhase {
    /// Resting state showing current registration status (`enabled`).
    Idle {
        /// Whether `HKCU\...\Winlogon\Shell` currently points to `arke-shellguard`.
        enabled: bool,
    },
    /// Running `arke-shellguard --dry-run` pre-flight check off the UI thread.
    CheckingDryRun,
    /// `HKCU\...\Winlogon\Shell` was written; waiting up to [`CONFIRM_SECONDS`] for confirmation.
    AwaitingConfirm {
        /// Remaining seconds before automatic revert to Windows Explorer.
        seconds_left: u8,
    },
    /// User confirmed keeping Arke Shell (takes effect on next sign-in).
    Confirmed,
}

impl SwitchPhase {
    /// Advances a 1-second timer tick; returns `(next_phase, should_auto_revert)`.
    #[must_use]
    pub(crate) const fn on_tick(self) -> (Self, bool) {
        match self {
            Self::AwaitingConfirm { seconds_left } if seconds_left <= 1 => {
                (Self::Idle { enabled: false }, true)
            }
            Self::AwaitingConfirm { seconds_left } => (
                Self::AwaitingConfirm {
                    seconds_left: seconds_left - 1,
                },
                false,
            ),
            other => (other, false),
        }
    }

    /// Transitions to [`Self::Confirmed`] when currently awaiting confirmation.
    #[must_use]
    pub(crate) const fn confirm(self) -> Self {
        match self {
            Self::AwaitingConfirm { .. } => Self::Confirmed,
            other => other,
        }
    }
}

/// Runs `arke-shellguard --dry-run` off the UI thread and returns the exact `Winlogon\Shell`
/// command string if all 5 watchdog recovery scenarios pass.
fn run_preflight_dry_run() -> Result<String, String> {
    let Some(guard) = paths::sibling_exe(GUARD_EXE_NAME) else {
        return Err("arke-shellguard.exe was not found alongside arke-shell.exe.".to_owned());
    };
    let mut cmd = std::process::Command::new(&guard);
    cmd.arg("--dry-run")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run arke-shellguard --dry-run: {e}"))?;
    if !out.status.success() {
        return Err("arke-shellguard --dry-run reported a recovery failure.".to_owned());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !stdout.contains("\"all_passed\": true") {
        return Err("arke-shellguard --dry-run did not confirm all_passed.".to_owned());
    }
    Ok(format!("\"{}\" --shell", guard.display()))
}

fn current_shell_enabled() -> bool {
    #[cfg(windows)]
    {
        arke_shellguard::win::registry::read_hkcu_shell()
            .is_some_and(|v| v.to_ascii_lowercase().contains("arke-shell"))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn write_hkcu_shell_command(command: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        arke_shellguard::win::registry::set_hkcu_shell(command).map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    {
        let _ = command;
        Ok(())
    }
}

fn clear_hkcu_shell_command() -> Result<(), String> {
    #[cfg(windows)]
    {
        arke_shellguard::win::registry::clear_hkcu_shell().map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

/// GPUI modal managing the opt-in per-user `Winlogon\Shell` switch with 15-second auto-revert.
pub(crate) struct ShellSwitchView {
    focus: FocusHandle,
    phase: SwitchPhase,
    note: Option<String>,
    on_close: CloseCallback,
}

impl ShellSwitchView {
    /// Creates a new [`ShellSwitchView`], probing current HKCU registration off the UI thread.
    pub(crate) fn new(on_close: CloseCallback, cx: &mut Context<Self>) -> Self {
        let view = Self {
            focus: cx.focus_handle(),
            phase: SwitchPhase::Idle { enabled: false },
            note: None,
            on_close,
        };
        let (tx, rx) = flume::bounded(1);
        arke_platform::spawn_thread("shell-hkcu-read", move || {
            let _ = tx.send(current_shell_enabled());
        });
        cx.spawn(async move |this, cx| {
            if let Ok(enabled) = rx.recv_async().await {
                let _ = this.update(cx, |this, cx| {
                    this.phase = SwitchPhase::Idle { enabled };
                    cx.notify();
                });
            }
        })
        .detach();
        view
    }

    fn begin_enable(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.phase,
            SwitchPhase::CheckingDryRun | SwitchPhase::AwaitingConfirm { .. }
        ) {
            return;
        }
        self.phase = SwitchPhase::CheckingDryRun;
        self.note = Some("Running arke-shellguard --dry-run safety proof…".to_owned());
        cx.notify();

        let (tx, rx) = flume::bounded(1);
        arke_platform::spawn_thread("shell-switch-enable", move || {
            let res = run_preflight_dry_run().and_then(|cmd| write_hkcu_shell_command(&cmd));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.recv_async().await else {
                return;
            };
            let started = this
                .update(cx, |this, cx| match res {
                    Ok(()) => {
                        this.phase = SwitchPhase::AwaitingConfirm {
                            seconds_left: CONFIRM_SECONDS,
                        };
                        this.note = Some(
                            "Click Keep Arke Shell within 15 seconds or Explorer will be restored automatically."
                                .to_owned(),
                        );
                        cx.notify();
                        true
                    }
                    Err(err) => {
                        this.phase = SwitchPhase::Idle { enabled: false };
                        this.note = Some(err);
                        cx.notify();
                        false
                    }
                })
                .unwrap_or(false);

            if !started {
                return;
            }
            for _ in 0..CONFIRM_SECONDS {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let keep_ticking = this
                    .update(cx, |this, cx| {
                        let (next, auto_revert) = this.phase.on_tick();
                        this.phase = next;
                        if auto_revert {
                            this.revert_to_explorer(
                                Some("Countdown expired — reverted HKCU Winlogon\\Shell back to Windows Explorer."),
                                cx,
                            );
                            return false;
                        }
                        cx.notify();
                        matches!(this.phase, SwitchPhase::AwaitingConfirm { .. })
                    })
                    .unwrap_or(false);
                if !keep_ticking {
                    break;
                }
            }
        })
        .detach();
    }

    fn revert_to_explorer(&mut self, reason: Option<&'static str>, cx: &mut Context<Self>) {
        self.phase = SwitchPhase::Idle { enabled: false };
        if let Some(msg) = reason {
            self.note = Some(msg.to_owned());
        }
        cx.notify();
        let (tx, rx) = flume::bounded(1);
        arke_platform::spawn_thread("shell-switch-revert", move || {
            let _ = tx.send(clear_hkcu_shell_command());
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.recv_async().await {
                let _ = this.update(cx, |this, cx| {
                    if let Err(err) = res {
                        this.note = Some(format!("Failed to clear HKCU Shell: {err}"));
                    } else if this.note.is_none() {
                        this.note =
                            Some("Restored Windows Explorer as your logon shell.".to_owned());
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" {
            if matches!(self.phase, SwitchPhase::AwaitingConfirm { .. }) {
                self.revert_to_explorer(Some("Cancelled — reverted back to Windows Explorer."), cx);
            } else {
                (self.on_close)(window, cx);
            }
        }
    }
}

impl Focusable for ShellSwitchView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for ShellSwitchView {
    #[expect(
        clippy::too_many_lines,
        reason = "renders disclosure, countdown confirmation, and safe revert buttons together"
    )]
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let actions = match self.phase {
            SwitchPhase::Idle { enabled: false } => div()
                .flex()
                .items_center()
                .justify_end()
                .gap(theme::s_8())
                .child(
                    Button::new("sw-close", "Close")
                        .variant(ButtonVariant::Subtle)
                        .size(ButtonSize::Small)
                        .key_stop()
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            (this.on_close)(window, cx);
                        })),
                )
                .child(
                    Button::new("sw-enable", "Enable Arke Shell (Per-User)…")
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Small)
                        .key_stop()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.begin_enable(cx);
                        })),
                ),
            SwitchPhase::Idle { enabled: true } | SwitchPhase::Confirmed => div()
                .flex()
                .items_center()
                .justify_end()
                .gap(theme::s_8())
                .child(
                    Button::new("sw-revert", "Restore Windows Explorer")
                        .variant(ButtonVariant::Danger)
                        .size(ButtonSize::Small)
                        .key_stop()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.revert_to_explorer(None, cx);
                        })),
                )
                .child(
                    Button::new("sw-done", "Done")
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Small)
                        .key_stop()
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            (this.on_close)(window, cx);
                        })),
                ),
            SwitchPhase::CheckingDryRun => div()
                .flex()
                .items_center()
                .justify_end()
                .child(
                    div()
                        .text_size(theme::fs_12())
                        .text_color(theme::text_subtle())
                        .child("Verifying watchdog…"),
                ),
            SwitchPhase::AwaitingConfirm { seconds_left } => div()
                .flex()
                .items_center()
                .justify_between()
                .gap(theme::s_8())
                .child(
                    div()
                        .text_size(theme::fs_12())
                        .font_weight(theme::FW_STRONG)
                        .text_color(theme::danger())
                        .child(format!("Auto-reverting in {seconds_left} s…")),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(theme::s_6())
                        .child(
                            Button::new("sw-revert-now", "Revert Now")
                                .variant(ButtonVariant::Subtle)
                                .size(ButtonSize::Small)
                                .key_stop()
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.revert_to_explorer(
                                        Some("Reverted HKCU Winlogon\\Shell back to Windows Explorer."),
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new("sw-confirm-keep", "Keep Arke Shell")
                                .variant(ButtonVariant::Primary)
                                .size(ButtonSize::Small)
                                .key_stop()
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.phase = this.phase.confirm();
                                    this.note = Some(
                                        "Confirmed! Sign out and back in to start Windows in Explorer-less Arke Shell mode."
                                            .to_owned(),
                                    );
                                    cx.notify();
                                })),
                        ),
                ),
        };

        div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .ui_font()
            .size_full()
            .p(gpui::px(crate::launcher::view::LAUNCHER_SHADOW_PAD))
            .bg(theme::clear())
            .child(
                div()
                    .size_full()
                    .p(theme::s_16())
                    .bg(theme::overlay())
                    .text_color(theme::text())
                    .border_1()
                    .border_color(theme::line())
                    .rounded(theme::r_12())
                    .shadow(theme::elev_menu())
                    .flex()
                    .flex_col()
                    .justify_between()
                    .gap(theme::s_12())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_8())
                    .child(
                        div()
                            .text_size(theme::fs_14())
                            .font_weight(theme::FW_STRONG)
                            .child("Explorer-less Windows Shell Mode (Per-User HKCU)"),
                    )
                    .child(
                        div()
                            .text_size(theme::fs_12())
                            .text_color(theme::text_subtle())
                            .child(
                                "Sets HKCU\\...\\Winlogon\\Shell to arke-shellguard.exe --shell (never touches HKLM). \
                                 Safety nets: Safe Mode, holding Shift at sign-in, Ctrl+Alt+Shift+Esc panic hotkey, and \
                                 automatic crash-loop fallback to explorer.exe.",
                            ),
                    )
                    .child(
                        div()
                            .p(theme::s_8())
                            .rounded(theme::r_8())
                            .bg(theme::card())
                            .border_1()
                            .border_color(theme::line())
                            .text_size(theme::fs_11())
                            .text_color(theme::text_subtle())
                            .child(
                                "Known Windows 11 limits without explorer.exe: Win+Tab Task View, Snap Assist, and \
                                 Windows Action Center are unavailable; elevated Administrator windows block user-level \
                                 keyboard hooks via UIPI (clicking the Arke taskbar still works).",
                            ),
                    )
                    .when_some(self.note.clone(), |el, msg| {
                        el.child(
                            div()
                                .text_size(theme::fs_12())
                                .text_color(theme::text())
                                .child(msg),
                        )
                    }),
            )
            .child(actions),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_auto_reverts_when_reaching_zero_and_confirms_cleanly() {
        let mut p = SwitchPhase::AwaitingConfirm { seconds_left: 2 };
        let (next, rev) = p.on_tick();
        assert_eq!(next, SwitchPhase::AwaitingConfirm { seconds_left: 1 });
        assert!(!rev);

        p = next;
        let (next2, rev2) = p.on_tick();
        assert_eq!(next2, SwitchPhase::Idle { enabled: false });
        assert!(rev2);

        let confirmed = SwitchPhase::AwaitingConfirm { seconds_left: 10 }.confirm();
        assert_eq!(confirmed, SwitchPhase::Confirmed);
    }
}
