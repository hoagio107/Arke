// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Modal dialogs for editing per-file notes, creating manual collections, and creating smart
//! folders.

use std::path::PathBuf;

use arke_catalog::store::{SmartScope, TagColor, split_display_path};
use gpui::{
    AnyElement, ClickEvent, Context, Entity, FocusHandle, Focusable as _, KeyDownEvent,
    MouseDownEvent, SharedString, Subscription, Window, div, prelude::*,
};
use rust_i18n::t;

use super::Workspace;
use crate::catalog_store::CatalogStore;
use crate::components::{
    Button, ButtonSize, ButtonVariant, Dialog, DialogButtons, DialogWidth, field,
};
use crate::text_input::{InputEvent, TextInput};
use crate::theme;

/// Which catalog form modal is currently open over the workspace.
pub(super) enum CatalogModalKind {
    /// Edit or clear the user note on `path`.
    EditNote {
        path: PathBuf,
        note: Entity<TextInput>,
    },
    /// Create a new manual collection seeded with `targets`.
    NewCollection {
        targets: Vec<PathBuf>,
        name: Entity<TextInput>,
        color: TagColor,
    },
    /// Create a new dynamic smart folder backed by a search query.
    NewSmartFolder {
        name: Entity<TextInput>,
        query: Entity<TextInput>,
        color: TagColor,
        current_folder: Option<PathBuf>,
        use_current_folder: bool,
    },
}

/// Active catalog modal state owned by [`Workspace`].
pub(super) struct CatalogModal {
    kind: CatalogModalKind,
    focus: FocusHandle,
    subs: Vec<Subscription>,
}

impl Workspace {
    /// Opens the "Edit note" modal for `path`.
    pub(super) fn open_edit_note_modal(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = CatalogStore::try_global(cx)
            .and_then(|s| s.read(cx).note_for(&path).map(ToOwned::to_owned))
            .unwrap_or_default();
        let had_note = !existing.is_empty();
        let placeholder = t!("catalog.note_placeholder").into_owned();
        let note = cx.new(|cx| {
            let mut input = TextInput::new(placeholder, cx).key_stop();
            if had_note {
                input.set_text(existing, cx);
                input.select_all_text(cx);
            }
            input
        });
        let sub = cx.subscribe_in(&note, window, Self::on_catalog_modal_input);
        let focus = cx.focus_handle();
        let input_focus = note.read(cx).focus_handle(cx);
        if !had_note {
            Self::maybe_recover_ads_for(path.clone(), Some(note.clone()), cx);
        }
        self.pages.catalog_modal = Some(CatalogModal {
            kind: CatalogModalKind::EditNote { path, note },
            focus,
            subs: vec![sub],
        });
        window.focus(&input_focus, cx);
        cx.notify();
    }

    /// When a local NTFS item has no catalog metadata yet (e.g. it was moved or renamed outside
    /// Arke), checks its `:arke.tags` / `:arke.note` streams off the UI thread and imports them.
    fn maybe_recover_ads_for(
        path: PathBuf,
        note_input: Option<Entity<TextInput>>,
        cx: &mut Context<Self>,
    ) {
        let ads_on = crate::settings::SettingsStore::try_global(cx)
            .is_some_and(|s| s.read(cx).settings.sync_catalog_ads);
        if !ads_on || arke_core::site::off_disk(&path) {
            return;
        }
        if let Some(store) = CatalogStore::try_global(cx)
            && store.read(cx).badge_summary(&path).is_some()
        {
            return;
        }
        let (tx, rx) = flume::bounded(1);
        crate::catalog_ads::probe_item_async(path.clone(), tx);
        cx.spawn(async move |this, cx| {
            let Ok(streams) = rx.recv_async().await else {
                return;
            };
            let _ = this.update(cx, |_, cx| {
                let imported = CatalogStore::global(cx)
                    .update(cx, |cat, cx| cat.import_from_ads(&path, &streams, cx));
                if imported
                    && let Some(input) = note_input
                    && let Some(note) = streams.note
                    && input.read(cx).committed_text().trim().is_empty()
                {
                    input.update(cx, |inp, cx| {
                        inp.set_text(note, cx);
                        inp.select_all_text(cx);
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens the "New collection" modal seeded with `targets`.
    pub(super) fn open_new_collection_modal(
        &mut self,
        targets: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let placeholder = t!("catalog.collection_name_placeholder").into_owned();
        let name = cx.new(|cx| TextInput::new(placeholder, cx).key_stop());
        let sub = cx.subscribe_in(&name, window, Self::on_catalog_modal_input);
        let focus = cx.focus_handle();
        let input_focus = name.read(cx).focus_handle(cx);
        self.pages.catalog_modal = Some(CatalogModal {
            kind: CatalogModalKind::NewCollection {
                targets,
                name,
                color: TagColor::Blue,
            },
            focus,
            subs: vec![sub],
        });
        window.focus(&input_focus, cx);
        cx.notify();
    }

    /// Opens the "New smart folder" modal.
    pub(super) fn open_new_smart_folder_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name_ph = t!("catalog.collection_name_placeholder").into_owned();
        let query_ph = t!("catalog.smart_query_placeholder").into_owned();
        let name = cx.new(|cx| TextInput::new(name_ph, cx).key_stop());
        let query = cx.new(|cx| TextInput::new(query_ph, cx).key_stop());
        let sub_n = cx.subscribe_in(&name, window, Self::on_catalog_modal_input);
        let sub_q = cx.subscribe_in(&query, window, Self::on_catalog_modal_input);
        let focus = cx.focus_handle();
        let input_focus = name.read(cx).focus_handle(cx);
        let current_folder = self
            .active_view()
            .read(cx)
            .display_path()
            .filter(|p| !arke_core::site::off_disk(p))
            .map(std::path::Path::to_path_buf);
        self.pages.catalog_modal = Some(CatalogModal {
            kind: CatalogModalKind::NewSmartFolder {
                name,
                query,
                color: TagColor::Purple,
                current_folder,
                use_current_folder: false,
            },
            focus,
            subs: vec![sub_n, sub_q],
        });
        window.focus(&input_focus, cx);
        cx.notify();
    }

    fn on_catalog_modal_input(
        &mut self,
        _: &Entity<TextInput>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Confirm => self.submit_catalog_modal(window, cx),
            InputEvent::Cancel => self.dismiss_catalog_modal(window, cx),
            InputEvent::Changed => cx.notify(),
        }
    }

    pub(super) fn dismiss_catalog_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pages.catalog_modal.take().is_some() {
            self.focus_active(window, cx);
            cx.notify();
        }
    }

    fn submit_catalog_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(modal) = self.pages.catalog_modal.take() else {
            return;
        };
        let store = CatalogStore::global(cx);
        let CatalogModal { kind, focus, subs } = modal;
        let reopen = match kind {
            CatalogModalKind::EditNote { path, note } => {
                let text = note.read(cx).committed_text();
                store.update(cx, |cat, cx| cat.set_note(&path, Some(&text), cx));
                None
            }
            CatalogModalKind::NewCollection {
                targets,
                name,
                color,
            } => {
                let text = name.read(cx).committed_text();
                let created = store.update(cx, |cat, cx| {
                    cat.create_manual_collection(&text, color, targets.clone(), cx)
                });
                if let Some(col) = created {
                    self.open_catalog_collection(col.id, false, window, cx);
                    None
                } else {
                    Some(CatalogModalKind::NewCollection {
                        targets,
                        name,
                        color,
                    })
                }
            }
            CatalogModalKind::NewSmartFolder {
                name,
                query,
                color,
                current_folder,
                use_current_folder,
            } => {
                let title = name.read(cx).committed_text();
                let q = query.read(cx).committed_text();
                let scope = if use_current_folder && let Some(path) = current_folder.clone() {
                    SmartScope::Folder { path }
                } else {
                    SmartScope::AllDrives
                };
                let created = store.update(cx, |cat, cx| {
                    cat.create_smart_collection(&title, color, &q, scope, cx)
                });
                if let Some(col) = created {
                    self.open_catalog_collection(col.id, false, window, cx);
                    None
                } else {
                    Some(CatalogModalKind::NewSmartFolder {
                        name,
                        query,
                        color,
                        current_folder,
                        use_current_folder,
                    })
                }
            }
        };
        if let Some(kind) = reopen {
            self.pages.catalog_modal = Some(CatalogModal { kind, focus, subs });
        } else {
            self.focus_active(window, cx);
        }
        cx.notify();
    }

    fn set_catalog_modal_color(&mut self, color: TagColor, cx: &mut Context<Self>) {
        if let Some(modal) = self.pages.catalog_modal.as_mut() {
            match &mut modal.kind {
                CatalogModalKind::NewCollection { color: c, .. }
                | CatalogModalKind::NewSmartFolder { color: c, .. } => *c = color,
                CatalogModalKind::EditNote { .. } => {}
            }
            cx.notify();
        }
    }

    fn render_color_picker(selected: TagColor, cx: &mut Context<Self>) -> AnyElement {
        use crate::a11y::A11yExt as _;
        div()
            .flex()
            .items_center()
            .gap(theme::s_8())
            .children(TagColor::ALL.into_iter().map(|color| {
                let active = color == selected;
                let key = color.key();
                div()
                    .id(SharedString::from(format!("catalog-color-{key}")))
                    .a11y_toggle(key, active)
                    .size(theme::s_20())
                    .rounded(theme::R_FULL)
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(theme::tag_dot(key))
                    .when(active, |d| d.border_2().border_color(theme::text()))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.set_catalog_modal_color(color, cx);
                    }))
            }))
            .into_any_element()
    }

    /// Renders the active catalog form modal over the window, if any.
    pub(super) fn render_catalog_modal(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let modal = self.pages.catalog_modal.as_ref()?;
        let cancel_btn = Button::new("catalog-modal-cancel", t!("confirm.cancel"))
            .size(ButtonSize::Regular)
            .variant(ButtonVariant::Subtle)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.dismiss_catalog_modal(window, cx);
            }));
        let dialog = match &modal.kind {
            CatalogModalKind::EditNote { path, note } => {
                Self::render_edit_note_modal(path, note, &modal.focus, cancel_btn, window, cx)
            }
            CatalogModalKind::NewCollection { name, color, .. } => Self::render_name_color_modal(
                "catalog-new-col",
                t!("catalog.new_collection"),
                name,
                *color,
                &modal.focus,
                cancel_btn,
                window,
                cx,
            ),
            CatalogModalKind::NewSmartFolder {
                name,
                query,
                color,
                current_folder,
                use_current_folder,
            } => Self::render_smart_folder_modal(
                name,
                query,
                *color,
                current_folder.is_some(),
                *use_current_folder,
                &modal.focus,
                cancel_btn,
                window,
                cx,
            ),
        };
        // Catch Escape anywhere inside the modal (color swatches, tag pills, buttons, or inputs).
        Some(
            div()
                .absolute()
                .inset_0()
                .on_key_down(cx.listener(|this, e: &KeyDownEvent, window, cx| {
                    if e.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.dismiss_catalog_modal(window, cx);
                    }
                }))
                .child(dialog)
                .into_any_element(),
        )
    }

    fn render_name_color_modal(
        id: &'static str,
        title: std::borrow::Cow<'static, str>,
        name: &Entity<TextInput>,
        color: TagColor,
        focus: &FocusHandle,
        cancel_btn: Button,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let save_btn = Button::new("catalog-modal-ok", t!("catalog.create"))
            .size(ButtonSize::Regular)
            .variant(ButtonVariant::Primary)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.submit_catalog_modal(window, cx);
            }));
        Dialog::new(id, title)
            .width(DialogWidth::Form)
            .focus_scope(focus)
            .on_dismiss(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                this.dismiss_catalog_modal(window, cx);
            }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_12())
                    .child(field(name, window, cx))
                    .child(Self::render_color_picker(color, cx)),
            )
            .buttons(DialogButtons::new(cancel_btn, save_btn))
            .into_any_element()
    }

    fn render_edit_note_modal(
        path: &std::path::Path,
        note: &Entity<TextInput>,
        focus: &FocusHandle,
        cancel_btn: Button,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (title, _) = split_display_path(path);
        let clear_path = path.to_path_buf();
        let clear_btn = Button::new("catalog-note-clear", t!("catalog.clear_note"))
            .size(ButtonSize::Regular)
            .variant(ButtonVariant::Subtle)
            .key_stop()
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                CatalogStore::global(cx).update(cx, |cat, cx| {
                    cat.set_note(&clear_path, None, cx);
                });
                this.dismiss_catalog_modal(window, cx);
            }));
        let save_btn = Button::new("catalog-modal-ok", t!("catalog.save"))
            .size(ButtonSize::Regular)
            .variant(ButtonVariant::Primary)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.submit_catalog_modal(window, cx);
            }));
        Dialog::new("catalog-edit-note", t!("catalog.note"))
            .width(DialogWidth::Form)
            .message(title)
            .focus_scope(focus)
            .on_dismiss(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                this.dismiss_catalog_modal(window, cx);
            }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_8())
                    .child(field(note, window, cx))
                    .child(div().flex().justify_start().child(clear_btn)),
            )
            .buttons(DialogButtons::new(cancel_btn, save_btn))
            .into_any_element()
    }

    #[expect(clippy::too_many_arguments, reason = "smart folder modal fields")]
    fn render_smart_folder_modal(
        name: &Entity<TextInput>,
        query: &Entity<TextInput>,
        color: TagColor,
        has_current_folder: bool,
        use_current_folder: bool,
        focus: &FocusHandle,
        cancel_btn: Button,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let save_btn = Button::new("catalog-modal-ok", t!("catalog.create"))
            .size(ButtonSize::Regular)
            .variant(ButtonVariant::Primary)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.submit_catalog_modal(window, cx);
            }));
        let presets = [
            (
                t!("catalog.preset_design_7d").into_owned(),
                "ext:psd;psb;ai;cdr;svg dm:7d",
            ),
            (
                t!("catalog.preset_images_5mb").into_owned(),
                "type:image size:>5mb",
            ),
            (t!("catalog.preset_pdfs").into_owned(), "ext:pdf"),
        ];
        let q_entity = query.clone();
        let n_entity = name.clone();
        let scope_all = Button::new("smart-scope-all", t!("catalog.smart_scope_all"))
            .size(ButtonSize::Small)
            .key_stop()
            .variant(if use_current_folder {
                ButtonVariant::Subtle
            } else {
                ButtonVariant::Primary
            })
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.set_smart_scope(false, cx);
            }));
        let scope_cur = has_current_folder.then(|| {
            Button::new("smart-scope-cur", t!("catalog.smart_scope_current"))
                .size(ButtonSize::Small)
                .key_stop()
                .variant(if use_current_folder {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Subtle
                })
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.set_smart_scope(true, cx);
                }))
        });
        Dialog::new("catalog-new-smart", t!("catalog.new_smart_folder"))
            .width(DialogWidth::Form)
            .focus_scope(focus)
            .on_dismiss(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                this.dismiss_catalog_modal(window, cx);
            }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_8())
                    .child(field(name, window, cx))
                    .child(field(query, window, cx))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(theme::s_6())
                            .children(presets.into_iter().enumerate().map(
                                move |(ix, (label, q_str))| {
                                    let qe = q_entity.clone();
                                    let ne = n_entity.clone();
                                    let name_fill = label.clone();
                                    Button::new(("smart-preset", ix), label)
                                        .size(ButtonSize::Small)
                                        .variant(ButtonVariant::Quiet)
                                        .key_stop()
                                        .on_click(move |_, _, cx| {
                                            qe.update(cx, |inp, cx| {
                                                inp.set_text(q_str.to_owned(), cx);
                                            });
                                            if ne.read(cx).committed_text().trim().is_empty() {
                                                ne.update(cx, |inp, cx| {
                                                    inp.set_text(name_fill.clone(), cx);
                                                });
                                            }
                                        })
                                },
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::s_6())
                            .pt(theme::s_2())
                            .child(scope_all)
                            .children(scope_cur),
                    )
                    .child(Self::render_color_picker(color, cx)),
            )
            .buttons(DialogButtons::new(cancel_btn, save_btn))
            .into_any_element()
    }

    fn set_smart_scope(&mut self, current: bool, cx: &mut Context<Self>) {
        if let Some(CatalogModal {
            kind:
                CatalogModalKind::NewSmartFolder {
                    use_current_folder, ..
                },
            ..
        }) = self.pages.catalog_modal.as_mut()
        {
            *use_current_folder = current;
            cx.notify();
        }
    }
}
