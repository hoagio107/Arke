// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! On-demand "Check locking apps" modal (`inuse::holders` / Linux `open_files::holders`).
//!
//! Runs lock inspection strictly off the UI thread with a generation guard, displays each locking
//! application name and PID, and provides Refresh and Copy actions.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arke_core::path::shown_name;
use gpui::{
    AnyElement, ClickEvent, Context, FocusHandle, KeyDownEvent, MouseDownEvent, Role, Task, Window,
    div, prelude::*, svg,
};
use rust_i18n::t;

use super::Workspace;
use crate::a11y::A11yExt as _;
use crate::assets::Icon;
use crate::components::{Button, ButtonSize, ButtonVariant, Dialog, DialogButtons, DialogWidth};
use crate::explorer::spawn_thread;
use crate::shell::Holder;
use crate::theme;

/// Current scan state of [`LocksModal`].
#[derive(Clone, Debug, PartialEq, Eq)]
enum ScanState {
    Scanning,
    Done(Vec<Holder>),
}

/// Active "Who's using this?" modal state owned by [`Workspace`].
pub(super) struct LocksModal {
    path: PathBuf,
    state: ScanState,
    copied: bool,
    generation: u64,
    focus: FocusHandle,
    scan_task: Option<Task<()>>,
}

/// Formats a plain-text summary of `holders` for clipboard copying.
fn format_holders_report(path: &Path, holders: &[Holder]) -> String {
    let mut out = format!("{}\n", path.display());
    for holder in holders {
        let _ = writeln!(out, "{} (PID {})", holder.app, holder.pid);
    }
    out
}

impl Workspace {
    /// Opens the "Check locking apps" modal for `path` and starts scanning off the UI thread.
    pub(super) fn open_locks_modal(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus = cx.focus_handle();
        let next_gen = self
            .pages
            .locks_modal
            .as_ref()
            .map_or(1, |m| m.generation.wrapping_add(1));
        self.pages.locks_modal = Some(LocksModal {
            path,
            state: ScanState::Scanning,
            copied: false,
            generation: next_gen,
            focus: focus.clone(),
            scan_task: None,
        });
        window.focus(&focus, cx);
        self.start_locks_scan(cx);
        cx.notify();
    }

    /// Re-runs lock inspection for the currently open modal.
    fn refresh_locks_modal(&mut self, cx: &mut Context<Self>) {
        if let Some(modal) = self.pages.locks_modal.as_mut() {
            modal.generation = modal.generation.wrapping_add(1);
            modal.state = ScanState::Scanning;
            modal.copied = false;
        } else {
            return;
        }
        self.start_locks_scan(cx);
        cx.notify();
    }

    fn start_locks_scan(&mut self, cx: &mut Context<Self>) {
        let Some(modal) = self.pages.locks_modal.as_mut() else {
            return;
        };
        let path = modal.path.clone();
        let expected_gen = modal.generation;
        let shell = Arc::clone(&self.services.shell);
        let (tx, rx) = flume::bounded::<Vec<Holder>>(1);
        spawn_thread("arke-check-locks", move || {
            let mut holders = shell.file_holders(&path);
            holders.sort_by(|a, b| {
                a.app
                    .to_ascii_lowercase()
                    .cmp(&b.app.to_ascii_lowercase())
                    .then_with(|| a.pid.cmp(&b.pid))
            });
            holders.dedup_by(|a, b| a.pid == b.pid && a.app == b.app);
            let _ = tx.send(holders);
        });
        modal.scan_task = Some(cx.spawn(async move |this, cx| {
            let Ok(holders) = rx.recv_async().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if let Some(modal) = this.pages.locks_modal.as_mut()
                    && modal.generation == expected_gen
                {
                    modal.state = ScanState::Done(holders);
                    modal.scan_task = None;
                    cx.notify();
                }
            });
        }));
    }

    /// Copies the discovered locking apps list to the clipboard on a background thread.
    fn copy_locks_report(&mut self, cx: &mut Context<Self>) {
        let Some(modal) = self.pages.locks_modal.as_mut() else {
            return;
        };
        let ScanState::Done(holders) = &modal.state else {
            return;
        };
        if holders.is_empty() {
            return;
        }
        let report = format_holders_report(&modal.path, holders);
        modal.copied = true;
        let shell = Arc::clone(&self.services.shell);
        spawn_thread("arke-copy-locks", move || {
            let _ = shell.set_clipboard_text(&report);
        });
        cx.notify();
    }

    /// Closes the "Check locking apps" modal and restores focus to the active pane.
    pub(super) fn dismiss_locks_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pages.locks_modal.take().is_some() {
            self.focus_active(window, cx);
            cx.notify();
        }
    }

    /// Renders the "Check locking apps" modal when open.
    pub(super) fn render_locks_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let modal = self.pages.locks_modal.as_ref()?;
        let item_name = shown_name(&modal.path);
        let item_path = modal.path.display().to_string();

        let refresh_btn = Button::new("locks-modal-refresh", t!("locks.refresh"))
            .size(ButtonSize::Regular)
            .variant(ButtonVariant::Subtle)
            .disabled(matches!(modal.state, ScanState::Scanning))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.refresh_locks_modal(cx);
            }));

        let close_btn = Button::new("locks-modal-close", t!("locks.close"))
            .size(ButtonSize::Regular)
            .variant(ButtonVariant::Primary)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.dismiss_locks_modal(window, cx);
            }));

        let copy_btn = match &modal.state {
            ScanState::Done(holders) if !holders.is_empty() => {
                let label = if modal.copied {
                    t!("locks.copied")
                } else {
                    t!("locks.copy")
                };
                Some(
                    Button::new("locks-modal-copy", label)
                        .size(ButtonSize::Regular)
                        .variant(ButtonVariant::Subtle)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.copy_locks_report(cx);
                        })),
                )
            }
            _ => None,
        };

        let body = render_locks_body(&modal.state);

        let mut buttons = DialogButtons::new(refresh_btn, close_btn);
        if let Some(copy) = copy_btn {
            buttons = buttons.between(copy);
        }

        let dialog = Dialog::new("locks-inspector-modal", t!("locks.title"))
            .width(DialogWidth::Form)
            .focus_scope(&modal.focus)
            .on_dismiss(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                this.dismiss_locks_modal(window, cx);
            }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_8())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::s_2())
                            .child(
                                div()
                                    .text_size(theme::fs_13())
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme::text())
                                    .truncate()
                                    .child(item_name),
                            )
                            .child(
                                div()
                                    .text_size(theme::fs_12())
                                    .text_color(theme::text_muted())
                                    .truncate()
                                    .child(item_path),
                            ),
                    )
                    .child(body),
            )
            .buttons(buttons);

        Some(
            div()
                .absolute()
                .inset_0()
                .on_key_down(cx.listener(|this, e: &KeyDownEvent, window, cx| {
                    if e.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.dismiss_locks_modal(window, cx);
                    }
                }))
                .child(dialog)
                .into_any_element(),
        )
    }
}

fn render_locks_body(state: &ScanState) -> AnyElement {
    match state {
        ScanState::Scanning => {
            let status = t!("locks.scanning").into_owned();
            div()
                .id("locks-scanning")
                .a11y_live(Role::Status, status.clone())
                .flex()
                .items_center()
                .gap(theme::s_8())
                .py(theme::s_12())
                .text_size(theme::fs_13())
                .text_color(theme::text_muted())
                .child(
                    svg()
                        .path(Icon::Lock.path())
                        .size(theme::icon())
                        .text_color(theme::signal()),
                )
                .child(status)
                .into_any_element()
        }
        ScanState::Done(holders) if holders.is_empty() => {
            let status = t!("locks.none").into_owned();
            div()
                .id("locks-none")
                .a11y_live(Role::Status, status.clone())
                .flex()
                .items_center()
                .gap(theme::s_8())
                .py(theme::s_12())
                .text_size(theme::fs_13())
                .text_color(theme::text_muted())
                .child(
                    svg()
                        .path(Icon::Check.path())
                        .size(theme::icon())
                        .text_color(theme::tag_dot("green")),
                )
                .child(status)
                .into_any_element()
        }
        ScanState::Done(holders) => render_holders_list(holders),
    }
}

fn render_holders_list(holders: &[Holder]) -> AnyElement {
    let count_label = t!("locks.found_count", count = holders.len()).into_owned();
    let rows = holders.iter().enumerate().map(|(ix, holder)| {
        let pid_label = t!("locks.pid", pid = holder.pid).into_owned();
        div()
            .id(("locks-row", ix))
            .flex()
            .items_center()
            .justify_between()
            .gap(theme::s_8())
            .px(theme::s_8())
            .py(theme::s_6())
            .rounded(theme::r_8())
            .bg(theme::card())
            .border_1()
            .border_color(theme::line())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(theme::s_8())
                    .child(
                        svg()
                            .path(Icon::Lock.path())
                            .size(theme::icon_sm())
                            .flex_none()
                            .text_color(theme::tag_dot("amber")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(theme::fs_13())
                            .text_color(theme::text())
                            .child(holder.app.clone()),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(theme::fs_12())
                    .text_color(theme::text_muted())
                    .child(pid_label),
            )
    });
    div()
        .flex()
        .flex_col()
        .gap(theme::s_8())
        .child(
            div()
                .id("locks-found-summary")
                .a11y_live(Role::Status, count_label.clone())
                .text_size(theme::fs_13())
                .text_color(theme::text())
                .child(count_label),
        )
        .child(
            div()
                .id("locks-list")
                .max_h(theme::scaled_px(240.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(theme::s_4())
                .children(rows),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_holders_report_lists_path_and_each_process() {
        let holders = vec![
            Holder {
                app: "CorelDRAW".to_owned(),
                pid: 4120,
            },
            Holder {
                app: "Photoshop".to_owned(),
                pid: 8892,
            },
        ];
        let text = format_holders_report(Path::new(r"C:\Design\poster.psd"), &holders);
        assert!(text.contains(r"C:\Design\poster.psd"));
        assert!(text.contains("CorelDRAW (PID 4120)"));
        assert!(text.contains("Photoshop (PID 8892)"));
    }
}
