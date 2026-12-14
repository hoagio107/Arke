//! Lightweight GPUI `Alt+Tab` window switcher for Explorer-less `Shell` mode.

use std::sync::Arc;

use arke_ui::a11y::A11yExt as _;
use arke_ui::keynav::KeyStop as _;
use arke_ui::theme::{self, UiFont as _};
use gpui::{
    AnyElement, ClickEvent, Context, FocusHandle, Focusable, KeyDownEvent, Role, SharedString,
    Window, div, prelude::*, px,
};

use crate::launcher::view::CloseCallback;
use crate::taskbar::model::RunningWindow;
use crate::taskbar::windows::toggle_or_activate_window;

/// Keyboard-driven window switcher overlay (`Tab`/`Shift+Tab`/`↑`/`↓`/`Enter`/`Esc`).
pub(crate) struct SwitcherView {
    focus: FocusHandle,
    windows: Vec<RunningWindow>,
    selected: usize,
    on_close: CloseCallback,
}

impl SwitcherView {
    /// Creates a new [`SwitcherView`] pre-selecting the second window (most recent background app)
    /// when more than one window is open.
    pub(crate) fn new(
        windows: Vec<RunningWindow>,
        on_close: CloseCallback,
        cx: &mut Context<Self>,
    ) -> Self {
        let selected = usize::from(windows.len() > 1);
        Self {
            focus: cx.focus_handle(),
            windows,
            selected,
            on_close,
        }
    }

    /// Advances selection to the next window (called when `Alt+Tab` is tapped repeatedly).
    pub(crate) fn cycle_next(&mut self, cx: &mut Context<Self>) {
        if !self.windows.is_empty() {
            self.selected = (self.selected + 1) % self.windows.len();
            cx.notify();
        }
    }

    fn activate_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = self.windows.get(self.selected) {
            let hwnd = target.hwnd;
            arke_platform::spawn_thread("shell-switcher-activate", move || {
                toggle_or_activate_window(hwnd);
            });
        }
        (self.on_close)(window, cx);
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" => (self.on_close)(window, cx),
            "tab" if event.keystroke.modifiers.shift => {
                if !self.windows.is_empty() {
                    self.selected = if self.selected == 0 {
                        self.windows.len() - 1
                    } else {
                        self.selected - 1
                    };
                    cx.notify();
                }
            }
            "tab" | "down" | "right" => self.cycle_next(cx),
            "up" | "left" => {
                if !self.windows.is_empty() {
                    self.selected = if self.selected == 0 {
                        self.windows.len() - 1
                    } else {
                        self.selected - 1
                    };
                    cx.notify();
                }
            }
            "enter" => self.activate_selected(window, cx),
            _ => {}
        }
    }
}

impl Focusable for SwitcherView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for SwitcherView {
    #[expect(
        clippy::too_many_lines,
        reason = "renders the Alt+Tab window switcher overlay rows and header together"
    )]
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<AnyElement> = if self.windows.is_empty() {
            vec![
                div()
                    .p(theme::s_16())
                    .text_size(theme::fs_12())
                    .text_color(theme::text_subtle())
                    .child("No open windows.")
                    .into_any_element(),
            ]
        } else {
            self.windows
                .iter()
                .enumerate()
                .map(|(i, w)| {
                    let is_sel = i == self.selected;
                    let hwnd = w.hwnd;
                    let on_close = Arc::clone(&self.on_close);
                    div()
                        .id(SharedString::from(format!("sw-win-{i}")))
                        .key_stop()
                        .a11y(Role::Button, w.title.clone())
                        .cursor_pointer()
                        .px(theme::s_12())
                        .py(theme::s_8())
                        .rounded(theme::r_8())
                        .bg(if is_sel {
                            theme::signal_wash()
                        } else {
                            theme::clear()
                        })
                        .border_1()
                        .border_color(if is_sel {
                            theme::signal_line()
                        } else {
                            theme::clear()
                        })
                        .hover(|s| s.bg(theme::wash()))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(theme::s_12())
                        .on_click(move |_: &ClickEvent, window, cx| {
                            arke_platform::spawn_thread("shell-sw-click", move || {
                                toggle_or_activate_window(hwnd);
                            });
                            (on_close)(window, cx);
                        })
                        .child(
                            div()
                                .text_size(theme::fs_13())
                                .font_weight(if is_sel {
                                    theme::FW_STRONG
                                } else {
                                    gpui::FontWeight::NORMAL
                                })
                                .text_color(theme::text())
                                .truncate()
                                .child(w.title.clone()),
                        )
                        .child(
                            div()
                                .text_size(theme::fs_11())
                                .text_color(theme::text_subtle())
                                .child(w.app_name.clone()),
                        )
                        .into_any_element()
                })
                .collect()
        };

        div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .ui_font()
            .size_full()
            .p(px(crate::launcher::view::LAUNCHER_SHADOW_PAD))
            .bg(theme::clear())
            .child(
                div()
                    .size_full()
                    .p(theme::s_12())
                    .bg(theme::overlay())
                    .text_color(theme::text())
                    .border_1()
                    .border_color(theme::line())
                    .rounded(theme::r_12())
                    .shadow(theme::elev_menu())
                    .flex()
                    .flex_col()
                    .gap(theme::s_8())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .pb(theme::s_6())
                            .border_b_1()
                            .border_color(theme::line())
                            .child(
                                div()
                                    .text_size(theme::fs_13())
                                    .font_weight(theme::FW_STRONG)
                                    .child("Switch Window"),
                            )
                            .child(
                                div()
                                    .text_size(theme::fs_11())
                                    .text_color(theme::text_subtle())
                                    .child("Tab / Enter / Esc"),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .gap(theme::s_4())
                            .children(rows),
                    )
                    .child(div().h(px(2.0))),
            )
    }
}
