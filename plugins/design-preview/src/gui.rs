//! Standalone dark-mode GPUI companion app for configuring and testing Arke Design Preview.
//!
//! Only initialized when `arke-design-preview.exe` is launched interactively (no `--serve` /
//! `--test` / `--install` flags). Provides:
//! - One-click **Install / Update in Arke** & **Uninstall** into `%APPDATA%\Arke\plugins\design-preview\`.
//! - Live format toggles grouped by category (Adobe Design, CorelDRAW, Illustration & Layout,
//!   3D Models, CAD Drawings) — every change writes `plugin.json` immediately so Arke picks it up
//!   without a restart.
//! - Render quality preset (`800 px` / `1600 px` / `2400 px`) & Windows Shell fallback toggle.
//! - Built-in interactive **Live File Tester** (pick any supported file, view rendered preview,
//!   step through multi-page artboards/pages, inspect metadata and decode time).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use arke_ui::a11y::A11yExt as _;
use arke_ui::assets::{Assets, Icon};
use arke_ui::components::{Button, ButtonSize, ButtonVariant, Switch};
use arke_ui::theme::{self, UiFont as _};
use gpui::{
    AnyElement, App, AppContext, Bounds, ClickEvent, Context, ObjectFit, RenderImage, SharedString,
    Window, WindowBounds, WindowOptions, div, img, prelude::*, px, size, svg,
};
use gpui_platform::application;
use image::RgbaImage;

use crate::decoders;
use crate::protocol::{
    ALL_FORMATS, FormatGroup, PLUGIN_NAME, PluginConfig, QUALITY_PRESETS, install_into,
    is_installed_in, load_config_in, plugin_install_dir, save_config_in, uninstall_from,
};

struct PreviewTestResult {
    path: PathBuf,
    image: Arc<RenderImage>,
    width: u32,
    height: u32,
    page: u32,
    pages: u32,
    elapsed_ms: f64,
    meta: Vec<(String, String)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SaveState {
    Idle,
    Saving,
    SavingDirty,
}

struct CompanionApp {
    install_dir: Option<PathBuf>,
    installed: bool,
    io_busy: bool,
    config: PluginConfig,
    /// Monotonic edit counter so an initial background load never overwrites user edits and
    /// serialized saves always persist the latest config in order.
    config_gen: u64,
    save_state: SaveState,
    status_banner: Option<(String, bool)>,
    scroll: gpui::ScrollHandle,
    test_loading: bool,
    test_generation: u64,
    test_result: Option<PreviewTestResult>,
    test_error: Option<String>,
}

impl CompanionApp {
    fn new(cx: &mut Context<Self>) -> Self {
        let install_dir = plugin_install_dir();
        if let Some(dir) = install_dir.clone() {
            cx.spawn(async move |this, cx| {
                let (installed, config) = cx
                    .background_spawn(async move { (is_installed_in(&dir), load_config_in(&dir)) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.installed = installed;
                    // Never clobber toggles the user already changed while disk load ran.
                    if this.config_gen == 0 {
                        this.config = config;
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        Self {
            install_dir,
            installed: false,
            io_busy: false,
            config: PluginConfig::default(),
            config_gen: 0,
            save_state: SaveState::Idle,
            status_banner: None,
            scroll: gpui::ScrollHandle::new(),
            test_loading: false,
            test_generation: 0,
            test_result: None,
            test_error: None,
        }
    }

    fn replace_test_result(&mut self, next: Option<PreviewTestResult>, cx: &mut Context<Self>) {
        if let Some(old) = std::mem::replace(&mut self.test_result, next) {
            let old_img = old.image;
            cx.defer(move |cx| cx.drop_image(old_img, None));
        }
    }

    fn persist_config(&mut self, cx: &mut Context<Self>) {
        self.config_gen = self.config_gen.wrapping_add(1);
        let Some(dir) = self.install_dir.clone() else {
            cx.notify();
            return;
        };
        if self.save_state != SaveState::Idle {
            // Coalesce rapid toggles: the active writer will flush the latest snapshot next.
            self.save_state = SaveState::SavingDirty;
            cx.notify();
            return;
        }
        self.save_state = SaveState::Saving;
        let cfg = self.config.clone();
        let installed = self.installed;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_spawn(async move { save_config_in(&dir, &cfg) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let dirty = this.save_state == SaveState::SavingDirty;
                this.save_state = SaveState::Idle;
                if dirty {
                    this.persist_config(cx);
                    return;
                }
                match res {
                    Ok(()) => {
                        if installed {
                            this.status_banner = Some((
                                "Saved — Foldy picks up changes live (no restart needed)."
                                    .to_owned(),
                                false,
                            ));
                        }
                    }
                    Err(err) => {
                        this.status_banner =
                            Some((format!("Could not save settings: {err}"), true));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn install_or_update(&mut self, cx: &mut Context<Self>) {
        if self.io_busy {
            return;
        }
        let Some(dir) = self.install_dir.clone() else {
            self.status_banner = Some(("Could not locate Arke's plugins folder.".to_owned(), true));
            cx.notify();
            return;
        };
        self.io_busy = true;
        let cfg = self.config.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_spawn(async move { install_into(&dir, &cfg) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.io_busy = false;
                match res {
                    Ok(path) => {
                        this.installed = true;
                        this.status_banner = Some((
                            format!(
                                "Installed in {}. Arke will preview enabled formats automatically.",
                                path.display()
                            ),
                            false,
                        ));
                    }
                    Err(err) => {
                        this.status_banner = Some((format!("Installation failed: {err}"), true));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn uninstall(&mut self, cx: &mut Context<Self>) {
        if self.io_busy {
            return;
        }
        let Some(dir) = self.install_dir.clone() else {
            return;
        };
        self.io_busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_spawn(async move { uninstall_from(&dir) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.io_busy = false;
                match res {
                    Ok(()) => {
                        this.installed = false;
                        this.status_banner = Some((
                            "Uninstalled from Arke. Built-in Arke previews remain active."
                                .to_owned(),
                            false,
                        ));
                    }
                    Err(err) => {
                        this.status_banner = Some((format!("Uninstall failed: {err}"), true));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_ext(&mut self, ext: &str, on: bool, cx: &mut Context<Self>) {
        if on {
            self.config.extensions.insert(ext.to_owned());
        } else {
            self.config.extensions.remove(ext);
        }
        self.persist_config(cx);
    }

    fn set_group_enabled(&mut self, group: FormatGroup, on: bool, cx: &mut Context<Self>) {
        for spec in ALL_FORMATS.iter().filter(|f| f.group == group) {
            if on {
                self.config.extensions.insert(spec.ext.to_owned());
            } else {
                self.config.extensions.remove(spec.ext);
            }
        }
        self.persist_config(cx);
    }

    fn pick_and_test_file(cx: &mut Context<Self>) {
        let patterns = ALL_FORMATS
            .iter()
            .map(|f| format!("*.{}", f.ext))
            .collect::<Vec<_>>()
            .join(";");
        cx.spawn(async move |this, cx| {
            let picked = cx
                .background_spawn(async move { pick_design_file(&patterns) })
                .await;
            if let Some(path) = picked {
                let _ = this.update(cx, |this, cx| this.run_test_preview(path, 0, cx));
            }
        })
        .detach();
    }

    fn run_test_preview(&mut self, path: PathBuf, page: u32, cx: &mut Context<Self>) {
        self.test_generation = self.test_generation.wrapping_add(1);
        let generation = self.test_generation;
        self.test_loading = true;
        self.test_error = None;
        let cfg = self.config.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let started = Instant::now();
                    let decoded = decoders::decode_file(&path, page, cfg.max_side, &cfg)?;
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    let (w, h) = decoded.image.dimensions();
                    let image = rgba_to_render_image(decoded.image)
                        .ok_or_else(|| "failed to upload preview texture".to_owned())?;
                    Ok::<PreviewTestResult, String>(PreviewTestResult {
                        path,
                        image,
                        width: w,
                        height: h,
                        page: decoded.page,
                        pages: decoded.pages,
                        elapsed_ms,
                        meta: decoded.meta,
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.test_generation != generation {
                    if let Ok(stale) = outcome {
                        let stale_img = stale.image;
                        cx.defer(move |cx| cx.drop_image(stale_img, None));
                    }
                    return;
                }
                this.test_loading = false;
                match outcome {
                    Ok(res) => {
                        this.replace_test_result(Some(res), cx);
                        this.test_error = None;
                    }
                    Err(err) => {
                        this.replace_test_result(None, cx);
                        this.test_error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let enabled_count = self.config.extensions.len();
        let total_count = ALL_FORMATS.len();
        let status_label = if self.installed {
            if self.config.enabled {
                format!("Installed in Arke · {enabled_count}/{total_count} formats active")
            } else {
                "Installed in Arke · Paused".to_owned()
            }
        } else {
            "Not installed in Arke yet".to_owned()
        };
        let dot_color = if self.installed && self.config.enabled {
            theme::signal()
        } else {
            theme::text_subtle()
        };

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(theme::s_16())
            .p(theme::s_16())
            .rounded(theme::r_12())
            .bg(theme::card())
            .border_1()
            .border_color(theme::line())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .child(
                        div().flex().items_center().gap(theme::s_8()).child(
                            div()
                                .text_size(theme::fs_15())
                                .font_weight(theme::FW_STRONG)
                                .child(format!("{PLUGIN_NAME} v{}", env!("CARGO_PKG_VERSION"))),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::s_6())
                            .text_size(theme::fs_12())
                            .text_color(theme::text_muted())
                            .child(
                                div()
                                    .size(theme::s_8())
                                    .rounded(theme::R_FULL)
                                    .bg(dot_color),
                            )
                            .child(status_label),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_8())
                    .child(
                        Button::new(
                            "btn-install",
                            if self.installed {
                                "Update in Arke"
                            } else {
                                "Install in Arke"
                            },
                        )
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Regular)
                        .disabled(self.io_busy)
                        .key_stop()
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                this.install_or_update(cx);
                            },
                        )),
                    )
                    .when(self.installed, |d| {
                        d.child(
                            Button::new("btn-uninstall", "Uninstall")
                                .variant(ButtonVariant::DangerOutline)
                                .size(ButtonSize::Regular)
                                .disabled(self.io_busy)
                                .key_stop()
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.uninstall(cx);
                                })),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_options_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let entity = cx.entity();
        let entity_shell = cx.entity();
        let quality_buttons = QUALITY_PRESETS.iter().map(|&(side, label)| {
            let active = self.config.max_side == side;
            Button::new(SharedString::from(format!("q-{side}")), label)
                .variant(if active {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Standard
                })
                .size(ButtonSize::Small)
                .key_stop()
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.config.max_side = side;
                    this.persist_config(cx);
                }))
        });

        div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme::s_12())
            .px(theme::s_16())
            .py(theme::s_12())
            .rounded(theme::r_12())
            .bg(theme::card())
            .border_1()
            .border_color(theme::line())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_12())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::s_8())
                            .child(
                                div()
                                    .text_size(theme::fs_12())
                                    .text_color(theme::text_muted())
                                    .child("Plugin active"),
                            )
                            .child(
                                Switch::new("sw-master", self.config.enabled)
                                    .label("Plugin active")
                                    .key_stop()
                                    .on_toggle(move |on, _, cx| {
                                        entity.update(cx, |this, cx| {
                                            this.config.enabled = on;
                                            this.persist_config(cx);
                                        });
                                    }),
                            ),
                    )
                    .when(cfg!(windows), |d| {
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(theme::s_8())
                                .child(
                                    div()
                                        .text_size(theme::fs_12())
                                        .text_color(theme::text_muted())
                                        .child("Windows Shell fallback"),
                                )
                                .child(
                                    Switch::new("sw-shell", self.config.allow_shell_fallback)
                                        .label("Windows Shell fallback")
                                        .key_stop()
                                        .on_toggle(move |on, _, cx| {
                                            entity_shell.update(cx, |this, cx| {
                                                this.config.allow_shell_fallback = on;
                                                this.persist_config(cx);
                                            });
                                        }),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_6())
                    .child(
                        div()
                            .text_size(theme::fs_12())
                            .text_color(theme::text_subtle())
                            .child("Quality:"),
                    )
                    .children(quality_buttons),
            )
            .into_any_element()
    }

    fn render_format_groups(&self, cx: &mut Context<Self>) -> AnyElement {
        let cards = FormatGroup::ALL
            .into_iter()
            .enumerate()
            .map(|(gix, group)| {
                let specs: Vec<_> = ALL_FORMATS.iter().filter(|f| f.group == group).collect();
                let all_on = specs.iter().all(|f| self.config.extensions.contains(f.ext));
                let rows = specs.into_iter().map(|spec| {
                    let on = self.config.extensions.contains(spec.ext);
                    let ext = spec.ext;
                    let entity = cx.entity();
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .py(theme::s_4())
                        .child(
                            div()
                                .text_size(theme::fs_12())
                                .text_color(if on {
                                    theme::text()
                                } else {
                                    theme::text_subtle()
                                })
                                .child(spec.label),
                        )
                        .child(
                            Switch::new(SharedString::from(format!("sw-{ext}")), on)
                                .label(spec.label)
                                .key_stop()
                                .on_toggle(move |next, _, cx| {
                                    entity.update(cx, |this, cx| this.toggle_ext(ext, next, cx));
                                }),
                        )
                });

                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_6())
                    .p(theme::s_12())
                    .rounded(theme::r_12())
                    .bg(theme::card())
                    .border_1()
                    .border_color(theme::line())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .pb(theme::s_4())
                            .border_b_1()
                            .border_color(theme::line())
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_size(theme::fs_13())
                                            .font_weight(theme::FW_STRONG)
                                            .child(group.title()),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme::fs_11())
                                            .text_color(theme::text_subtle())
                                            .child(group.subtitle()),
                                    ),
                            )
                            .child(
                                Button::new(
                                    SharedString::from(format!("grp-all-{gix}")),
                                    if all_on { "Disable all" } else { "Enable all" },
                                )
                                .variant(ButtonVariant::Subtle)
                                .size(ButtonSize::Small)
                                .key_stop()
                                .on_click(cx.listener(
                                    move |this, _: &ClickEvent, _, cx| {
                                        this.set_group_enabled(group, !all_on, cx);
                                    },
                                )),
                            ),
                    )
                    .children(rows)
            });

        div()
            .id("format-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .pr(theme::s_4())
            .children(cards)
            .into_any_element()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "renders the live preview tester panel with image, pager, and metadata"
    )]
    fn render_tester_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let body: AnyElement = if self.test_loading {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(theme::fs_12())
                .text_color(theme::text_subtle())
                .child("Rendering preview…")
                .into_any_element()
        } else if let Some(err) = &self.test_error {
            div()
                .id("test-error")
                .a11y_live(gpui::Role::Alert, err.clone())
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .gap(theme::s_8())
                .p(theme::s_12())
                .text_size(theme::fs_12())
                .text_color(theme::danger())
                .child(
                    svg()
                        .path(Icon::Warning.path())
                        .size(theme::icon_sm())
                        .flex_none()
                        .text_color(theme::danger()),
                )
                .child(err.clone())
                .into_any_element()
        } else if let Some(res) = &self.test_result {
            let filename = res
                .path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            let prev_path = res.path.clone();
            let next_path = res.path.clone();
            let cur_page = res.page;
            let total_pages = res.pages;
            let meta_rows = res.meta.iter().map(|(k, v)| {
                div()
                    .flex()
                    .justify_between()
                    .gap(theme::s_8())
                    .text_size(theme::fs_11())
                    .child(div().text_color(theme::text_subtle()).child(k.clone()))
                    .child(div().text_color(theme::text()).truncate().child(v.clone()))
            });

            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(theme::s_8())
                .child(
                    div()
                        .h(theme::scaled_px(250.0))
                        .w_full()
                        .rounded(theme::r_8())
                        .bg(theme::surface())
                        .border_1()
                        .border_color(theme::line())
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            img(Arc::clone(&res.image))
                                .size_full()
                                .object_fit(ObjectFit::Contain),
                        ),
                )
                .when(total_pages > 1, |d| {
                    d.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(theme::s_8())
                            .child(
                                Button::new("test-prev", "Prev")
                                    .size(ButtonSize::Small)
                                    .disabled(cur_page == 0)
                                    .key_stop()
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.run_test_preview(
                                            prev_path.clone(),
                                            cur_page.saturating_sub(1),
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                div()
                                    .text_size(theme::fs_12())
                                    .text_color(theme::text_muted())
                                    .child(format!("Page {} / {total_pages}", cur_page + 1)),
                            )
                            .child(
                                Button::new("test-next", "Next")
                                    .size(ButtonSize::Small)
                                    .disabled(cur_page + 1 >= total_pages)
                                    .key_stop()
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.run_test_preview(next_path.clone(), cur_page + 1, cx);
                                    })),
                            ),
                    )
                })
                .child(
                    div()
                        .text_size(theme::fs_12())
                        .font_weight(theme::FW_STRONG)
                        .truncate()
                        .child(filename),
                )
                .child(
                    div()
                        .text_size(theme::fs_11())
                        .text_color(theme::text_subtle())
                        .child(format!(
                            "{} × {} px · {:.1} ms",
                            res.width, res.height, res.elapsed_ms
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme::s_4())
                        .children(meta_rows),
                )
                .into_any_element()
        } else {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(theme::s_8())
                .p(theme::s_16())
                .text_size(theme::fs_12())
                .text_color(theme::text_subtle())
                .child("Pick a PSD, AI, CDR, STL, OBJ, GLB, DXF, or design file to test rendering live.")
                .into_any_element()
        };

        div()
            .w(theme::scaled_px(340.0))
            .flex_none()
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .p(theme::s_12())
            .rounded(theme::r_12())
            .bg(theme::card())
            .border_1()
            .border_color(theme::line())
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
                            .child("Live Preview Tester"),
                    )
                    .child(
                        Button::new("btn-pick-test", "Test a file…")
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .key_stop()
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                Self::pick_and_test_file(cx);
                            })),
                    ),
            )
            .child(body)
            .into_any_element()
    }
}

impl Render for CompanionApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .p(theme::s_16())
            .bg(theme::surface())
            .text_color(theme::text())
            .ui_font()
            .child(self.render_header(cx))
            .when_some(self.status_banner.as_ref(), |d, (msg, is_err)| {
                let role = if *is_err {
                    gpui::Role::Alert
                } else {
                    gpui::Role::Status
                };
                d.child(
                    div()
                        .id("status-banner")
                        .a11y_live(role, msg.clone())
                        .flex()
                        .items_center()
                        .gap(theme::s_8())
                        .px(theme::s_12())
                        .py(theme::s_8())
                        .rounded(theme::r_8())
                        .bg(if *is_err {
                            theme::danger_wash(false)
                        } else {
                            theme::signal_wash()
                        })
                        .border_1()
                        .border_color(if *is_err {
                            theme::danger_line()
                        } else {
                            theme::signal_line()
                        })
                        .text_size(theme::fs_12())
                        .text_color(theme::text())
                        .when(*is_err, |d| {
                            d.child(
                                svg()
                                    .path(Icon::Warning.path())
                                    .size(theme::icon_sm())
                                    .flex_none()
                                    .text_color(theme::danger()),
                            )
                        })
                        .child(msg.clone()),
                )
            })
            .child(self.render_options_bar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .gap(theme::s_12())
                    .child(self.render_format_groups(cx))
                    .child(self.render_tester_panel(cx)),
            )
    }
}

/// Converts an RGBA image to GPUI's BGRA `RenderImage`.
fn rgba_to_render_image(img: RgbaImage) -> Option<Arc<RenderImage>> {
    let (w, h) = img.dimensions();
    let mut bgra = img.into_raw();
    for p in bgra.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    let buf = RgbaImage::from_raw(w, h, bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buf)])))
}

#[cfg(windows)]
fn pick_design_file(patterns: &str) -> Option<PathBuf> {
    let req = arke_platform::types::PickRequest {
        title: "Choose a design, 3D, or CAD file to preview".to_owned(),
        filter_name: "Design, 3D & CAD files".to_owned(),
        patterns: patterns.to_owned(),
        folder: None,
        folders: false,
    };
    arke_platform::windows::picker::pick(&req, None)
        .ok()
        .flatten()
}

#[cfg(not(windows))]
fn pick_design_file(patterns: &str) -> Option<PathBuf> {
    let filter = format!("Design, 3D & CAD | {}", patterns.replace(';', " "));
    let out = std::process::Command::new("zenity")
        .args([
            "--file-selection",
            "--title=Choose a design, 3D, or CAD file to preview",
            &format!("--file-filter={filter}"),
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

/// Launches the standalone dark-mode GPUI companion window.
pub(crate) fn run() {
    theme::set_dark(true);
    application().with_assets(Assets).run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(900.0), px(700.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(740.0), px(540.0))),
            titlebar: Some(gpui::TitlebarOptions {
                title: Some(SharedString::from(PLUGIN_NAME)),
                ..Default::default()
            }),
            ..Default::default()
        };
        let _ = cx.open_window(options, |_window, cx| cx.new(CompanionApp::new));
        cx.activate(true);
    });
}
