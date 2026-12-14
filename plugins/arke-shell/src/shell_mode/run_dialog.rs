//! Lightweight `Win+R` Run dialog for Explorer-less `Shell` mode.

use arke_ui::components::{Button, ButtonSize, ButtonVariant};
use arke_ui::theme::{self, UiFont as _};
use gpui::{
    ClickEvent, Context, FocusHandle, Focusable, KeyDownEvent, Window, div, prelude::*, px,
};

use crate::launcher::launch::launch_target_async;
use crate::launcher::view::CloseCallback;

/// Splits a raw Run command line into `(program, arguments)` handling double-quoted paths cleanly.
#[must_use]
pub(crate) fn split_command_line(input: &str) -> Option<(String, String)> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(end_quote) = rest.find('"') {
            let prog = rest[..end_quote].trim().to_owned();
            let args = rest[end_quote + 1..].trim().to_owned();
            return (!prog.is_empty()).then_some((prog, args));
        }
        return Some((rest.trim().to_owned(), String::new()));
    }
    match trimmed.split_once(char::is_whitespace) {
        Some((prog, args)) => Some((prog.to_owned(), args.trim().to_owned())),
        None => Some((trimmed.to_owned(), String::new())),
    }
}

/// Interactive `Win+R` Run dialog GPUI view.
pub(crate) struct RunDialogView {
    focus: FocusHandle,
    input: String,
    on_close: CloseCallback,
}

impl RunDialogView {
    /// Creates a new [`RunDialogView`].
    pub(crate) fn new(on_close: CloseCallback, cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            input: String::new(),
            on_close,
        }
    }

    fn execute(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((prog, args)) = split_command_line(&self.input) {
            launch_target_async(prog, args, false);
            (self.on_close)(window, cx);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" => (self.on_close)(window, cx),
            "enter" => self.execute(window, cx),
            "backspace" => {
                self.input.pop();
                cx.notify();
            }
            _ => {
                if let Some(ch) = &event.keystroke.key_char
                    && !event.keystroke.modifiers.control
                    && !event.keystroke.modifiers.alt
                    && !ch.chars().any(char::is_control)
                {
                    self.input.push_str(ch);
                    cx.notify();
                }
            }
        }
    }
}

impl Focusable for RunDialogView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for RunDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
                            .gap(theme::s_4())
                            .child(
                                div()
                                    .text_size(theme::fs_14())
                                    .font_weight(theme::FW_STRONG)
                                    .child("Run"),
                            )
                            .child(
                                div()
                                    .text_size(theme::fs_12())
                                    .text_color(theme::text_subtle())
                                    .child("Type the name of a program, folder, document, or URL."),
                            ),
                    )
                    .child(
                        div()
                            .px(theme::s_12())
                            .h(px(34.0))
                            .rounded(theme::r_8())
                            .bg(theme::card())
                            .border_1()
                            .border_color(theme::line_strong())
                            .flex()
                            .items_center()
                            .text_size(theme::fs_13())
                            .text_color(if self.input.is_empty() {
                                theme::text_subtle()
                            } else {
                                theme::text()
                            })
                            .child(if self.input.is_empty() {
                                "e.g. notepad, cmd, C:\\Users\\...".to_owned()
                            } else {
                                self.input.clone()
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(theme::s_8())
                            .child(
                                Button::new("run-cancel", "Cancel")
                                    .variant(ButtonVariant::Subtle)
                                    .size(ButtonSize::Small)
                                    .key_stop()
                                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                        (this.on_close)(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("run-ok", "Run")
                                    .variant(ButtonVariant::Primary)
                                    .size(ButtonSize::Small)
                                    .key_stop()
                                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                        this.execute(window, cx);
                                    })),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_and_unquoted_run_commands() {
        assert_eq!(split_command_line("   "), None);
        assert_eq!(
            split_command_line("notepad"),
            Some(("notepad".to_owned(), String::new()))
        );
        assert_eq!(
            split_command_line("cmd /k dir"),
            Some(("cmd".to_owned(), "/k dir".to_owned()))
        );
        assert_eq!(
            split_command_line(r#""C:\Program Files\App\app.exe" --flag 1"#),
            Some((
                r"C:\Program Files\App\app.exe".to_owned(),
                "--flag 1".to_owned()
            ))
        );
    }
}
