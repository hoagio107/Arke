// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Modal dialog for PowerRename-style bulk renaming with live preview, wildcard captures,
//! dynamic tokens (`{n}`, `{name}`, `{ext}`, `{parent}`, `{date}`), conflict validation, and
//! full Ctrl+Z undo via `FileOp::RenameMany`.

use std::collections::HashSet;
use std::path::PathBuf;

use arke_catalog::bulk_rename::{
    RenameCase, RenameConflict, RenameItem, RenamePreviewRow, RenameRules, RenameTarget,
    plan_rename_ops, preview_batch, preview_name_list,
};
use gpui::{
    AnyElement, ClickEvent, Context, Entity, FocusHandle, Focusable as _, KeyDownEvent,
    MouseDownEvent, Role, SharedString, Subscription, Window, div, prelude::*, px, svg,
};

use super::Workspace;
use crate::a11y::A11yExt as _;
use crate::assets::Icon;
use crate::components::{
    Button, ButtonSize, ButtonVariant, Dialog, DialogButtons, DialogWidth, field,
};
use crate::explorer::Explorer;
use crate::text_input::{InputEvent, TextInput};
use crate::theme;

/// Cap rendered preview rows inside the dialog scroll box so 10,000-file batches stay instant.
const MAX_PREVIEW_ROWS: usize = 200;

/// Editing mode inside [`BatchRenameModal`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum BatchRenameMode {
    #[default]
    Pattern,
    NameList,
}

/// Active batch-rename modal state owned by [`super::pages::Pages`].
pub(super) struct BatchRenameModal {
    target_view: Entity<Explorer>,
    dir: PathBuf,
    items: Vec<RenameItem>,
    siblings: HashSet<String>,
    find_input: Entity<TextInput>,
    replace_input: Entity<TextInput>,
    prefix_input: Entity<TextInput>,
    suffix_input: Entity<TextInput>,
    ext_input: Entity<TextInput>,
    start_input: Entity<TextInput>,
    step_input: Entity<TextInput>,
    pad_input: Entity<TextInput>,
    case_sensitive: bool,
    use_wildcards: bool,
    case_mode: RenameCase,
    target: RenameTarget,
    /// Pattern rules vs 1-to-1 pasted name list (e.g. Excel column).
    mode: BatchRenameMode,
    /// Raw newline-separated list pasted from the clipboard in `NameList` mode.
    pasted_names: String,
    /// In `NameList` mode, keep each file's original extension when a pasted line omits one.
    keep_ext_on_paste: bool,
    preview: Vec<RenamePreviewRow>,
    changed_count: usize,
    conflict_count: usize,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl BatchRenameModal {
    fn rules(&self, cx: &gpui::App) -> RenameRules {
        let parse_usize = |input: &Entity<TextInput>, fallback: usize| {
            input
                .read(cx)
                .text()
                .trim()
                .parse::<usize>()
                .unwrap_or(fallback)
        };
        RenameRules {
            find: self.find_input.read(cx).text().to_owned(),
            replace: self.replace_input.read(cx).text().to_owned(),
            case_sensitive: self.case_sensitive,
            use_wildcards: self.use_wildcards,
            prefix: self.prefix_input.read(cx).text().to_owned(),
            suffix: self.suffix_input.read(cx).text().to_owned(),
            ext_override: self.ext_input.read(cx).text().to_owned(),
            num_start: parse_usize(&self.start_input, 1),
            num_step: parse_usize(&self.step_input, 1).max(1),
            num_pad: parse_usize(&self.pad_input, 2).min(12),
            case_mode: self.case_mode,
            target: self.target,
        }
    }

    fn recompute(&mut self, cx: &gpui::App) {
        self.preview = match self.mode {
            BatchRenameMode::NameList => preview_name_list(
                &self.items,
                &self.pasted_names,
                self.keep_ext_on_paste,
                &self.siblings,
            ),
            BatchRenameMode::Pattern => {
                let rules = self.rules(cx);
                preview_batch(&self.items, &rules, &self.siblings)
            }
        };
        self.changed_count = self.preview.iter().filter(|r| r.changed).count();
        self.conflict_count = self.preview.iter().filter(|r| r.conflict.is_some()).count();
    }

    const fn counts(&self) -> (usize, usize) {
        (self.changed_count, self.conflict_count)
    }
}

impl Workspace {
    /// Opens the PowerRename-style batch rename modal for `items` in `dir`.
    pub(super) fn open_batch_rename_modal(
        &mut self,
        target_view: Entity<Explorer>,
        dir: PathBuf,
        items: Vec<RenameItem>,
        siblings: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if items.is_empty() {
            return;
        }
        let make_input = |placeholder: String, initial: Option<&str>, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut input = TextInput::new(placeholder, cx).key_stop();
                if let Some(text) = initial {
                    input.set_text(text.to_owned(), cx);
                }
                input
            })
        };
        let find_input = make_input(t!("batch_rename.find_placeholder").into_owned(), None, cx);
        let replace_input = make_input(
            t!("batch_rename.replace_placeholder").into_owned(),
            None,
            cx,
        );
        let prefix_input = make_input(t!("batch_rename.prefix_placeholder").into_owned(), None, cx);
        let suffix_input = make_input(t!("batch_rename.suffix_placeholder").into_owned(), None, cx);
        let ext_input = make_input(t!("batch_rename.ext_placeholder").into_owned(), None, cx);
        let start_input = make_input("1".to_owned(), Some("1"), cx);
        let step_input = make_input("1".to_owned(), Some("1"), cx);
        let pad_input = make_input("2".to_owned(), Some("2"), cx);

        let all_inputs = [
            &find_input,
            &replace_input,
            &prefix_input,
            &suffix_input,
            &ext_input,
            &start_input,
            &step_input,
            &pad_input,
        ];
        let subs: Vec<Subscription> = all_inputs
            .into_iter()
            .map(|input| cx.subscribe_in(input, window, Self::on_batch_rename_input))
            .collect();

        let focus = cx.focus_handle();
        let initial_focus = find_input.read(cx).focus_handle(cx);
        let sibling_set: HashSet<String> = siblings.into_iter().collect();

        let mut modal = BatchRenameModal {
            target_view,
            dir,
            items,
            siblings: sibling_set,
            find_input,
            replace_input,
            prefix_input,
            suffix_input,
            ext_input,
            start_input,
            step_input,
            pad_input,
            case_sensitive: false,
            use_wildcards: false,
            case_mode: RenameCase::Unchanged,
            target: RenameTarget::StemOnly,
            mode: BatchRenameMode::Pattern,
            pasted_names: String::new(),
            keep_ext_on_paste: true,
            preview: Vec::new(),
            changed_count: 0,
            conflict_count: 0,
            focus,
            _subs: subs,
        };
        modal.recompute(cx);
        self.pages.batch_rename = Some(modal);
        window.focus(&initial_focus, cx);
        cx.notify();
    }

    fn on_batch_rename_input(
        &mut self,
        _: &Entity<TextInput>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Changed => {
                let Some(mut modal) = self.pages.batch_rename.take() else {
                    return;
                };
                modal.recompute(cx);
                self.pages.batch_rename = Some(modal);
                cx.notify();
            }
            InputEvent::Confirm => self.submit_batch_rename(window, cx),
            InputEvent::Cancel => self.dismiss_batch_rename(window, cx),
        }
    }

    fn dismiss_batch_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pages.batch_rename.take().is_some() {
            self.focus_active(window, cx);
            cx.notify();
        }
    }

    fn update_batch_rename_option(
        &mut self,
        f: impl FnOnce(&mut BatchRenameModal),
        cx: &mut Context<Self>,
    ) {
        let Some(mut modal) = self.pages.batch_rename.take() else {
            return;
        };
        f(&mut modal);
        modal.recompute(cx);
        self.pages.batch_rename = Some(modal);
        cx.notify();
    }

    fn submit_batch_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(modal) = self.pages.batch_rename.as_ref() else {
            return;
        };
        let (changed, conflicts) = modal.counts();
        if changed == 0 || conflicts > 0 {
            return;
        }
        let Some(modal) = self.pages.batch_rename.take() else {
            return;
        };
        let ops = plan_rename_ops(&modal.preview);
        let select: Vec<std::sync::Arc<str>> = modal
            .preview
            .iter()
            .filter(|r| r.changed && r.conflict.is_none())
            .map(|r| std::sync::Arc::from(r.proposed.as_str()))
            .collect();
        let dir = modal.dir;
        modal.target_view.update(cx, |explorer, cx| {
            explorer.apply_batch_rename(dir, ops, select, cx);
        });
        self.focus_active(window, cx);
        cx.notify();
    }

    /// Renders the active batch-rename modal dialog if open.
    pub(super) fn render_batch_rename_modal(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let modal = self.pages.batch_rename.as_ref()?;
        let (changed, conflicts) = modal.counts();
        let total = modal.preview.len();

        let cancel_btn = Button::new("batch-rename-cancel", t!("confirm.cancel"))
            .size(ButtonSize::Regular)
            .variant(ButtonVariant::Standard)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.dismiss_batch_rename(window, cx);
            }));

        let apply_label = if changed > 0 {
            t!("batch_rename.apply_count", count = changed).into_owned()
        } else {
            t!("batch_rename.apply").into_owned()
        };
        let apply_btn = Button::new("batch-rename-ok", apply_label)
            .size(ButtonSize::Regular)
            .variant(ButtonVariant::Primary)
            .disabled(changed == 0 || conflicts > 0)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.submit_batch_rename(window, cx);
            }));

        let mode_bar = Self::render_batch_mode_bar(modal, cx);
        let body = match modal.mode {
            BatchRenameMode::NameList => div()
                .flex()
                .flex_col()
                .gap(theme::s_12())
                .child(mode_bar)
                .child(Self::render_batch_list_controls(modal, total, cx))
                .child(
                    div()
                        .text_size(theme::fs_11())
                        .text_color(theme::text_subtle())
                        .child(t!("batch_rename.list_hint").into_owned()),
                )
                .child(Self::render_batch_preview(modal, changed, conflicts, total)),
            BatchRenameMode::Pattern => div()
                .flex()
                .flex_col()
                .gap(theme::s_12())
                .child(mode_bar)
                .child(Self::render_batch_inputs(modal, window, cx))
                .child(Self::render_batch_options(modal, cx))
                .child(
                    div()
                        .text_size(theme::fs_11())
                        .text_color(theme::text_subtle())
                        .child(t!("batch_rename.tokens_hint").into_owned()),
                )
                .child(Self::render_batch_preview(modal, changed, conflicts, total)),
        };

        Some(
            Dialog::new("batch-rename", t!("batch_rename.title"))
                .width(DialogWidth::Form)
                .w(theme::scaled_px(680.))
                .focus_scope(&modal.focus)
                .on_key_down(cx.listener(|this, e: &KeyDownEvent, window, cx| {
                    if e.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.dismiss_batch_rename(window, cx);
                    }
                }))
                .on_dismiss(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    this.dismiss_batch_rename(window, cx);
                }))
                .child(body)
                .buttons(DialogButtons::new(cancel_btn, apply_btn))
                .into_any_element(),
        )
    }

    fn render_batch_mode_bar(modal: &BatchRenameModal, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .items_center()
            .gap(theme::s_6())
            .child(
                Button::new("batch-mode-pattern", t!("batch_rename.mode_pattern"))
                    .size(ButtonSize::Small)
                    .variant(if modal.mode == BatchRenameMode::Pattern {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Standard
                    })
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.update_batch_rename_option(|m| m.mode = BatchRenameMode::Pattern, cx);
                    })),
            )
            .child(
                Button::new("batch-mode-list", t!("batch_rename.mode_list"))
                    .size(ButtonSize::Small)
                    .variant(if modal.mode == BatchRenameMode::NameList {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Standard
                    })
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.update_batch_rename_option(|m| m.mode = BatchRenameMode::NameList, cx);
                    })),
            )
            .into_any_element()
    }

    fn render_batch_list_controls(
        modal: &BatchRenameModal,
        total: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let line_count = modal
            .pasted_names
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count();
        div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(theme::s_8())
            .child(
                Button::new("batch-paste-list", t!("batch_rename.paste_list"))
                    .size(ButtonSize::Regular)
                    .variant(ButtonVariant::Standard)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                            this.update_batch_rename_option(|m| m.pasted_names = text, cx);
                        }
                    })),
            )
            .child(
                Button::new("batch-keep-ext", t!("batch_rename.keep_ext"))
                    .size(ButtonSize::Small)
                    .variant(if modal.keep_ext_on_paste {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Standard
                    })
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.update_batch_rename_option(
                            |m| m.keep_ext_on_paste = !m.keep_ext_on_paste,
                            cx,
                        );
                    })),
            )
            .when(!modal.pasted_names.is_empty(), |d| {
                d.child(
                    Button::new("batch-clear-list", t!("batch_rename.clear_list"))
                        .size(ButtonSize::Small)
                        .variant(ButtonVariant::Standard)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.update_batch_rename_option(|m| m.pasted_names.clear(), cx);
                        })),
                )
            })
            .child(
                div()
                    .ml_auto()
                    .text_size(theme::fs_11())
                    .text_color(theme::text_subtle())
                    .child(
                        t!("batch_rename.list_lines", lines = line_count, total = total)
                            .into_owned(),
                    ),
            )
            .into_any_element()
    }

    fn render_batch_inputs(
        modal: &BatchRenameModal,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let labeled = |label: String, input: &Entity<TextInput>, w: Option<gpui::Pixels>| {
            let mut box_el = div().flex().flex_col().gap(theme::s_4());
            box_el = match w {
                Some(px_w) => box_el.w(px_w).flex_none(),
                None => box_el.flex_1().min_w_0(),
            };
            box_el
                .child(
                    div()
                        .text_size(theme::fs_11())
                        .text_color(theme::text_subtle())
                        .child(label),
                )
                .child(field(input, window, cx))
        };

        div()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .child(
                div()
                    .flex()
                    .gap(theme::s_8())
                    .child(labeled(
                        t!("batch_rename.find").into_owned(),
                        &modal.find_input,
                        None,
                    ))
                    .child(labeled(
                        t!("batch_rename.replace").into_owned(),
                        &modal.replace_input,
                        None,
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap(theme::s_8())
                    .child(labeled(
                        t!("batch_rename.prefix").into_owned(),
                        &modal.prefix_input,
                        None,
                    ))
                    .child(labeled(
                        t!("batch_rename.suffix").into_owned(),
                        &modal.suffix_input,
                        None,
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap(theme::s_8())
                    .child(labeled(
                        t!("batch_rename.start").into_owned(),
                        &modal.start_input,
                        Some(theme::scaled_px(76.)),
                    ))
                    .child(labeled(
                        t!("batch_rename.step").into_owned(),
                        &modal.step_input,
                        Some(theme::scaled_px(76.)),
                    ))
                    .child(labeled(
                        t!("batch_rename.pad").into_owned(),
                        &modal.pad_input,
                        Some(theme::scaled_px(76.)),
                    ))
                    .child(labeled(
                        t!("batch_rename.extension").into_owned(),
                        &modal.ext_input,
                        None,
                    )),
            )
            .into_any_element()
    }

    fn render_case_buttons(
        case_mode: RenameCase,
        cx: &mut Context<Self>,
    ) -> impl IntoIterator<Item = Button> {
        [
            (
                "br-case-keep",
                t!("batch_rename.case_keep"),
                RenameCase::Unchanged,
            ),
            (
                "br-case-lower",
                t!("batch_rename.case_lower"),
                RenameCase::Lower,
            ),
            (
                "br-case-upper",
                t!("batch_rename.case_upper"),
                RenameCase::Upper,
            ),
            (
                "br-case-title",
                t!("batch_rename.case_title"),
                RenameCase::Title,
            ),
        ]
        .into_iter()
        .map(move |(id, label, mode)| {
            batch_chip(id, label.into_owned(), case_mode == mode).on_click(cx.listener(
                move |this, _: &ClickEvent, _, cx| {
                    this.update_batch_rename_option(|m| m.case_mode = mode, cx);
                },
            ))
        })
    }

    fn render_batch_options(modal: &BatchRenameModal, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme::s_8())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(theme::s_4())
                    .child(
                        batch_chip(
                            "br-opt-wildcards",
                            t!("batch_rename.wildcards").into_owned(),
                            modal.use_wildcards,
                        )
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                this.update_batch_rename_option(
                                    |m| m.use_wildcards = !m.use_wildcards,
                                    cx,
                                );
                            },
                        )),
                    )
                    .child(
                        batch_chip(
                            "br-opt-case",
                            t!("batch_rename.match_case").into_owned(),
                            modal.case_sensitive,
                        )
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                this.update_batch_rename_option(
                                    |m| m.case_sensitive = !m.case_sensitive,
                                    cx,
                                );
                            },
                        )),
                    )
                    .child(
                        batch_chip(
                            "br-opt-full",
                            t!("batch_rename.include_ext").into_owned(),
                            modal.target == RenameTarget::FullName,
                        )
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                this.update_batch_rename_option(
                                    |m| {
                                        m.target = match m.target {
                                            RenameTarget::StemOnly => RenameTarget::FullName,
                                            RenameTarget::FullName => RenameTarget::StemOnly,
                                        };
                                    },
                                    cx,
                                );
                            },
                        )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_4())
                    .children(Self::render_case_buttons(modal.case_mode, cx)),
            )
            .into_any_element()
    }

    fn render_batch_preview(
        modal: &BatchRenameModal,
        changed: usize,
        conflicts: usize,
        total: usize,
    ) -> AnyElement {
        let summary = if conflicts > 0 {
            t!("batch_rename.summary_conflicts", count = conflicts).into_owned()
        } else {
            t!("batch_rename.summary", changed = changed, total = total).into_owned()
        };
        let extra = total.saturating_sub(MAX_PREVIEW_ROWS);
        let summary_row = if conflicts > 0 {
            div()
                .id("batch-rename-summary")
                .a11y_live(Role::Alert, summary.clone())
                .flex()
                .items_center()
                .gap(theme::s_6())
                .text_size(theme::fs_12())
                .text_color(theme::danger())
                .child(
                    svg()
                        .path(Icon::Info.path())
                        .size(theme::icon_sm())
                        .text_color(theme::danger())
                        .flex_none(),
                )
                .child(summary)
        } else {
            div()
                .id("batch-rename-summary")
                .text_size(theme::fs_12())
                .text_color(theme::text_subtle())
                .child(summary)
        };
        div()
            .flex()
            .flex_col()
            .gap(theme::s_6())
            .child(summary_row)
            .child(
                div()
                    .id("batch-rename-preview")
                    .max_h(theme::scaled_px(220.))
                    .overflow_y_scroll()
                    .rounded(theme::r_8())
                    .border_1()
                    .border_color(theme::line())
                    .bg(theme::frame())
                    .flex()
                    .flex_col()
                    .children(
                        modal
                            .preview
                            .iter()
                            .take(MAX_PREVIEW_ROWS)
                            .map(render_preview_row),
                    )
                    .when(extra > 0, |d| {
                        d.child(
                            div()
                                .px(theme::s_8())
                                .py(theme::s_6())
                                .text_size(theme::fs_11())
                                .text_color(theme::text_subtle())
                                .child(t!("batch_rename.more_rows", count = extra).into_owned()),
                        )
                    })
                    .child(div().h(px(1.))),
            )
            .into_any_element()
    }
}

fn batch_chip(id: &'static str, label: String, active: bool) -> Button {
    Button::new(id, label)
        .size(ButtonSize::Small)
        .variant(if active {
            ButtonVariant::Primary
        } else {
            ButtonVariant::Quiet
        })
        .key_stop()
}

fn render_preview_row(row: &RenamePreviewRow) -> AnyElement {
    let badge = row.conflict.as_ref().map(|c| match c {
        RenameConflict::Empty => t!("batch_rename.err_empty").into_owned(),
        RenameConflict::InvalidName => t!("batch_rename.err_invalid").into_owned(),
        RenameConflict::DuplicateTarget => t!("batch_rename.err_duplicate").into_owned(),
        RenameConflict::AlreadyExists => t!("batch_rename.err_exists").into_owned(),
    });
    let target_color = if row.conflict.is_some() {
        theme::danger()
    } else if row.changed {
        theme::signal()
    } else {
        theme::text_subtle()
    };
    div()
        .flex()
        .items_center()
        .gap(theme::s_8())
        .px(theme::s_8())
        .py(theme::s_4())
        .border_b_1()
        .border_color(theme::line())
        .text_size(theme::fs_12())
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(if row.changed {
                    theme::text_subtle()
                } else {
                    theme::text()
                })
                .child(SharedString::from(row.original.clone())),
        )
        .child(
            div()
                .flex_none()
                .text_color(theme::text_subtle())
                .child("→"),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(target_color)
                .child(SharedString::from(row.proposed.clone())),
        )
        .children(badge.map(|msg| {
            div()
                .flex_none()
                .text_size(theme::fs_11())
                .text_color(theme::danger())
                .child(msg)
        }))
        .into_any_element()
}
