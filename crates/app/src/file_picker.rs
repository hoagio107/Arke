// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Arke as the Open / Save file dialog of other Windows applications (`crates/dialog`).
//!
//! `arke_dialog.dll` spawns `arke.exe --pick <pipe>`. Either the running resident Arke (through
//! `instance.rs`) or a fresh process reads the [`Request`] from the named pipe, opens a `Workspace`
//! window configured in picker mode (file-type filter, filename input, filter dropdown, OK /
//! Cancel, pin start folder, and "Use Windows' dialog for this app"), and writes one [`Response`]
//! back before closing.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::File;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arke_core::NavKind;
use arke_dialog::proto::{
    ClientMsg, CustomControl, CustomControlKind, CustomOption, CustomValue, DialogSync, Filter,
    Mode, PROTOCOL_VERSION, Request, Response, ServerMsg, first_ext, is_pick_pipe, read_msg,
    windows_apps_text, write_msg,
};
use gpui::{
    AnyElement, App, AppContext as _, Bounds, ClickEvent, Context, DisplayId, Entity, FocusHandle,
    Focusable as _, MouseButton, MouseDownEvent, Pixels, SharedString, Size, Subscription,
    TitlebarOptions, Window, WindowBounds, WindowOptions, anchored, deferred, div, prelude::*, px,
    size, svg,
};

use crate::app_windows::{bring_to_front, home_folder, window_app_id};
use crate::assets::Icon;
use crate::chrome::ChromeExt as _;
use crate::components::{
    Button, ButtonSize, ButtonVariant, Checkbox, Dialog, DialogButtons, Dropdown, DropdownOption,
    IconButton, IconButtonSize, dropdown_divider, field, field_frame,
};
use crate::explorer::{PickerFilter, Services, spawn_thread};
use crate::settings::SettingsStore;
use crate::text_input::{InputEvent, TextInput};
use crate::theme::UiFont as _;
use crate::workspace::{Workspace, tooltip};
use crate::{platform, theme};

/// At most this many currently open folders from Arke's normal windows are added as quick tabs.
const MORE_TABS: usize = 8;

/// Maximum wait when checking whether a candidate start folder exists (keeps sleeping network
/// shares from stalling dialog open).
const DIR_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Per-window picker state held by [`Workspace`].
pub(crate) struct PickSession {
    /// Original request received from `arke_dialog.dll`.
    pub(crate) req: Request,
    /// Command sender to the background pipe worker; [`Drop`] guarantees an unanswered dialog cancels.
    pipe_tx: RefCell<Option<flume::Sender<ClientMsg>>>,
    /// Number of in-flight live sync requests awaiting a [`DialogSync`] reply from the host app.
    pending_syncs: Cell<usize>,
    /// Current visible `IFileDialogCustomize` controls (updated live on `OnTypeChange` / control events).
    controls: RefCell<Vec<CustomControl>>,
    /// Dynamic OK button label set by the host app during a live callback, if any.
    ok_label_override: RefCell<Option<String>>,
    /// File name / folder name text input in the bottom strip.
    pub(crate) name_input: Entity<TextInput>,
    /// 1-based active filter index (matching COM `IFileDialog`).
    pub(crate) filter_ix: Cell<u32>,
    /// Whether the file-type dropdown menu is open.
    filter_open: Cell<bool>,
    /// Whether the Dialog Customize popover in the header is open.
    customize_open: Cell<bool>,
    /// Current values of app-supplied `IFileDialogCustomize` controls (`control_id -> value`).
    custom_values: RefCell<HashMap<u32, CustomValue>>,
    /// Text inputs backing `AddEditBox` custom controls (`control_id -> TextInput`).
    edit_inputs: RefCell<HashMap<u32, Entity<TextInput>>>,
    /// Last text pushed by the host app for each `AddEditBox`, so user edits aren't clobbered.
    edit_synced: RefCell<HashMap<u32, String>>,
    /// Subscriptions for `AddEditBox` text inputs.
    edit_subs: RefCell<HashMap<u32, Subscription>>,
    /// Which custom `Select` or `OpenDropDown` dropdown is currently open, if any.
    custom_open: Cell<Option<u32>>,
    /// Last synced file/folder selection from the active pane, so typing isn't clobbered.
    last_selection: RefCell<Vec<PathBuf>>,
    /// Active pane entity id and `Selection::revision()` last synced by [`sync_name`].
    last_sel_key: Cell<Option<(gpui::EntityId, u64)>>,
    /// Monotonic counter invalidating any stale background `accept` validation.
    accept_seq: Cell<u64>,
    /// Whether the user interacted with the list or edited the name box (Save mode keeps the
    /// caller's suggested filename until the user actually picks another item).
    touched: Cell<bool>,
    /// Inline validation error shown in the bottom strip (clears on typing or navigation).
    error: RefCell<Option<String>>,
    /// Pending overwrite confirmation path when saving over an existing file.
    overwrite_target: RefCell<Option<PathBuf>>,
    /// Focus scope for the overwrite confirmation dialog.
    overwrite_focus: FocusHandle,
    /// Subscription to [`Self::name_input`] events.
    input_sub: RefCell<Option<Subscription>>,
}

impl PickSession {
    /// Active file-type wildcard spec (`""` when no filters were supplied).
    pub(crate) fn patterns(&self) -> String {
        let idx = self.filter_ix.get().saturating_sub(1) as usize;
        self.req.filters.get(idx).map_or_default(|f| f.spec.clone())
    }

    /// Current [`PickerFilter`] to apply to panes in this picker window.
    pub(crate) fn picker_filter(&self) -> PickerFilter {
        PickerFilter {
            folders_only: self.req.mode == Mode::Folder,
            spec: self.patterns(),
        }
    }

    /// Window title for this picker session.
    pub(crate) fn window_title(&self) -> String {
        let base = if self.req.title.trim().is_empty() {
            mode_title(self.req.mode).into_owned()
        } else {
            self.req.title.clone()
        };
        let app = display_app_name(&self.req.app);
        if app.is_empty() {
            base
        } else {
            format!("{base} — {app}")
        }
    }

    /// Sends a live dialog event (`TypeChanged`, `ControlChanged`, `ControlActivating`) to the
    /// host app over the picker pipe worker without blocking the UI thread.
    pub(crate) fn send_live(&self, msg: ClientMsg) {
        if let Some(tx) = self.pipe_tx.borrow().as_ref() {
            self.pending_syncs.set(self.pending_syncs.get() + 1);
            let _ = tx.send(msg);
        }
    }

    /// Writes `resp` to the calling app's pipe exactly once, handing foreground back first.
    pub(crate) fn answer(&self, resp: Response) {
        if let Some(tx) = self.pipe_tx.borrow_mut().take() {
            if self.req.owner != 0 {
                let _ = platform::dialog::hand_foreground(self.req.owner);
            }
            let _ = tx.send(ClientMsg::Finish(resp));
        }
    }

    /// Whether the overwrite confirmation overlay is currently open.
    pub(crate) fn overwrite_open(&self) -> bool {
        self.overwrite_target.borrow().is_some()
    }

    /// Invalidates any in-flight background `accept()` validation.
    pub(crate) fn cancel_pending_accept(&self) {
        self.accept_seq.set(self.accept_seq.get().wrapping_add(1));
    }

    /// Closes any open picker dropdown or customize popover; returns `true` if one was open.
    pub(crate) fn close_popups(&self) -> bool {
        let a = self.filter_open.replace(false);
        let b = self.customize_open.replace(false);
        let c = self.custom_open.replace(None).is_some();
        a || b || c
    }
}

impl Drop for PickSession {
    fn drop(&mut self) {
        self.input_sub.borrow_mut().take();
        self.edit_subs.borrow_mut().clear();
        self.answer(Response {
            ok: false,
            paths: Vec::new(),
            filter_index: self.filter_ix.get(),
            windows: false,
            control_values: Vec::new(),
        });
    }
}

/// Spawns a dedicated pipe worker thread that processes live [`ClientMsg`] / [`ServerMsg::Sync`]
/// exchanges in strict 1-to-1 lockstep with `arke_dialog.dll` and finishes with [`ClientMsg::Finish`].
fn spawn_pipe_worker(
    mut pipe: File,
    owner: isize,
) -> (flume::Sender<ClientMsg>, flume::Receiver<DialogSync>) {
    let (cmd_tx, cmd_rx) = flume::unbounded::<ClientMsg>();
    let (sync_tx, sync_rx) = flume::unbounded::<DialogSync>();
    spawn_thread("picker-pipe", move || {
        let send_finish = |pipe: &mut File, resp: Response| {
            if let Err(err) = write_msg(pipe, &ClientMsg::Finish(resp)) {
                log::warn!("picker answer write failed: {err}");
                // Calling process may have died while its owner window was disabled: re-enable it.
                if owner != 0 {
                    platform::dialog::enable_window(owner);
                }
            }
        };
        loop {
            match cmd_rx.recv() {
                Ok(ClientMsg::Finish(resp)) => {
                    send_finish(&mut pipe, resp);
                    break;
                }
                Ok(live) => {
                    if let Err(err) = write_msg(&mut pipe, &live) {
                        log::warn!("picker live event write failed: {err}");
                        break;
                    }
                    match read_msg::<ServerMsg>(&mut pipe) {
                        Ok(ServerMsg::Sync(sync)) => {
                            let _ = sync_tx.send(sync);
                        }
                        Err(err) => {
                            log::warn!("picker live sync read failed: {err}");
                            break;
                        }
                    }
                }
                Err(_) => {
                    send_finish(&mut pipe, Response::default());
                    break;
                }
            }
        }
    });
    (cmd_tx, sync_rx)
}

/// Seeds `custom_values` from a slice of [`CustomControl`]s.
fn seed_custom_values(controls: &[CustomControl], values: &mut HashMap<u32, CustomValue>) {
    for ctrl in controls {
        match &ctrl.kind {
            CustomControlKind::Select { items, selected }
            | CustomControlKind::OpenDropDown { items, selected } => {
                if let Some(val) = (*selected).or_else(|| items.first().map(|o| o.id)) {
                    values.insert(ctrl.id, CustomValue::Int(val));
                }
            }
            CustomControlKind::Check { checked } => {
                values.insert(ctrl.id, CustomValue::Int(u32::from(*checked)));
            }
            CustomControlKind::Edit { text } => {
                values.insert(ctrl.id, CustomValue::Text(text.clone()));
            }
            CustomControlKind::Text => {}
        }
    }
}

/// Ensures every `Edit` custom control has a live [`TextInput`] entity and applies host-initiated
/// `SetEditBoxText` updates without clobbering what the user typed.
fn sync_edit_inputs(session: &PickSession, window: &mut Window, cx: &mut Context<Workspace>) {
    let controls = session.controls.borrow().clone();
    for ctrl in controls {
        let CustomControlKind::Edit { text } = ctrl.kind else {
            continue;
        };
        let existing = session.edit_inputs.borrow().get(&ctrl.id).cloned();
        if let Some(input) = existing {
            let changed_by_host = session
                .edit_synced
                .borrow()
                .get(&ctrl.id)
                .is_none_or(|prev| prev != &text);
            if changed_by_host {
                session
                    .edit_synced
                    .borrow_mut()
                    .insert(ctrl.id, text.clone());
                input.update(cx, |state, cx| state.set_text(text, cx));
            }
        } else {
            let placeholder: SharedString = ctrl.label.clone().into();
            let initial = text.clone();
            let input = cx.new(|cx| {
                let mut inp = TextInput::new(placeholder, cx).key_stop();
                if !initial.is_empty() {
                    inp.set_text(initial, cx);
                }
                inp
            });
            let sub = cx.subscribe_in(&input, window, |ws, _, event, window, cx| match event {
                InputEvent::Confirm => accept(ws, window, cx),
                InputEvent::Cancel => {
                    if let Some(s) = ws.picker()
                        && s.close_popups()
                    {
                        cx.notify();
                        return;
                    }
                    cancel(ws, window);
                }
                InputEvent::Changed => {}
            });
            session.edit_inputs.borrow_mut().insert(ctrl.id, input);
            session.edit_synced.borrow_mut().insert(ctrl.id, text);
            session.edit_subs.borrow_mut().insert(ctrl.id, sub);
        }
    }
}

/// Applies a live [`DialogSync`] update pushed by the host app (e.g. after `OnTypeChange`).
fn apply_sync(
    ws: &mut Workspace,
    sync: DialogSync,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(session) = ws.picker().cloned() else {
        return;
    };
    let remaining = session.pending_syncs.get().saturating_sub(1);
    session.pending_syncs.set(remaining);

    if let Some(name) = sync.file_name {
        let clean = Path::new(&name)
            .is_absolute()
            .then(|| Path::new(&name).file_name())
            .flatten()
            .map_or_else(|| name.clone(), |n| n.to_string_lossy().into_owned());
        if !clean.trim().is_empty() {
            session
                .name_input
                .update(cx, |input, cx| input.set_text(clean, cx));
        }
    }
    if let Some(ok) = sync.ok_label {
        *session.ok_label_override.borrow_mut() = (!ok.trim().is_empty()).then_some(ok);
    }
    if let Some(ix) = sync.filter_index {
        let ix = ix.max(1);
        if session.filter_ix.get() != ix {
            session.filter_ix.set(ix);
            ws.apply_picker_filter(session.picker_filter(), cx);
        }
    }
    if remaining == 0 {
        {
            let mut vals = session.custom_values.borrow_mut();
            seed_custom_values(&sync.controls, &mut vals);
        }
        if let Some(open_id) = session.custom_open.get()
            && !sync.controls.iter().any(|c| c.id == open_id)
        {
            session.custom_open.set(None);
        }
        *session.controls.borrow_mut() = sync.controls;
        sync_edit_inputs(&session, window, cx);
    }
    cx.notify();
}

/// Entry point for legacy Windows dialogs (`GetOpenFileNameW`, `GetSaveFileNameW`, and
/// `SHBrowseForFolderW`) captured out-of-process by `arke_platform::legacy_dialog`.
pub(crate) fn open_legacy(
    ask: arke_platform::legacy_dialog::LegacyDialogAsk,
    services: &Services,
    cx: &mut App,
) {
    use arke_platform::legacy_dialog::{LegacyDialogKind, LegacyDialogReply};
    let mode = match ask.kind {
        LegacyDialogKind::OldOpen => Mode::Open,
        LegacyDialogKind::OldSave => Mode::Save,
        LegacyDialogKind::BrowseFolder => Mode::Folder,
    };
    let req = Request {
        protocol_version: PROTOCOL_VERSION,
        mode,
        multi: false,
        title: ask.title,
        ok_label: ask.ok_label,
        folder: ask.initial_dir.map(|p| p.to_string_lossy().into_owned()),
        file_name: if mode == Mode::Folder {
            String::new()
        } else {
            ask.initial_name
        },
        filters: ask
            .filters
            .into_iter()
            .map(|(name, spec)| Filter { name, spec })
            .collect(),
        filter_index: ask.filter_index.max(1),
        default_ext: String::new(),
        overwrite_prompt: mode == Mode::Save,
        file_must_exist: mode == Mode::Open,
        show_hidden: false,
        owner: ask.owner,
        app: ask.app_name,
        folder_label: String::new(),
        folder_from_app: Some(false),
        controls: Vec::new(),
    };
    let (cmd_tx, cmd_rx) = flume::unbounded::<ClientMsg>();
    let (_sync_tx, sync_rx) = flume::bounded::<DialogSync>(1);
    let reply_tx = ask.reply;
    spawn_thread("legacy-picker-bridge", move || {
        let mut answered = false;
        while let Ok(msg) = cmd_rx.recv() {
            if let ClientMsg::Finish(resp) = msg {
                let reply = if resp.windows {
                    LegacyDialogReply::Fallback
                } else if resp.ok && !resp.paths.is_empty() {
                    LegacyDialogReply::Picked {
                        paths: resp.paths.into_iter().map(PathBuf::from).collect(),
                        filter_index: resp.filter_index,
                    }
                } else {
                    LegacyDialogReply::Cancel
                };
                let _ = reply_tx.send(reply);
                answered = true;
                break;
            }
        }
        if !answered {
            let _ = reply_tx.send(LegacyDialogReply::Cancel);
        }
    });
    let services = services.clone();
    cx.spawn(async move |cx| {
        let candidates = cx.update(|cx| {
            let store = SettingsStore::global(cx).read(cx);
            let key = app_key(&req);
            let pinned = store.settings.dialog_folders.get(&key).cloned();
            let last = store.settings.dialog_last_folders.get(&key).cloned();
            start_folders(pinned, last, &req)
        });
        let start_path = resolve_start_dir(candidates).await;
        cx.update(|cx| {
            open_picker_window_with_channel(cmd_tx, sync_rx, req, start_path, &services, cx);
        });
    })
    .detach();
}

/// Entry point for `--pick <pipe>` (both fresh launch and resident handoff): validates the pipe
/// name, reads the [`Request`] off the UI thread, and opens the picker window.
pub(crate) fn begin(pipe: String, services: &Services, cx: &mut App) {
    if !is_pick_pipe(&pipe) {
        log::warn!("picker: ignoring invalid pipe path {pipe:?}");
        return;
    }
    let services = services.clone();
    let (tx, rx) = flume::bounded(1);
    spawn_thread("picker-read", move || {
        let result = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe)
            .and_then(|mut file| {
                let req: Request = read_msg(&mut file)?;
                Ok((file, req))
            });
        let _ = tx.send(result);
    });
    cx.spawn(async move |cx| {
        match rx.recv_async().await {
            Ok(Ok((file, req))) => {
                if req.protocol_version != PROTOCOL_VERSION {
                    log::warn!(
                        "picker: protocol mismatch (dll={}, app={PROTOCOL_VERSION}); falling back to Windows dialog",
                        req.protocol_version
                    );
                    drop(file);
                    cx.update(quit_if_idle);
                    return;
                }
                // Probe start folder existence off the UI thread with a strict timeout.
                let candidates = cx.update(|cx| {
                    let store = SettingsStore::global(cx).read(cx);
                    let key = app_key(&req);
                    let pinned = store.settings.dialog_folders.get(&key).cloned();
                    let last = store.settings.dialog_last_folders.get(&key).cloned();
                    start_folders(pinned, last, &req)
                });
                let start_path = resolve_start_dir(candidates).await;
                cx.update(|cx| open_picker_window(file, req, start_path, &services, cx));
            }
            Ok(Err(err)) => {
                log::warn!("picker: failed to read request from pipe: {err}");
                cx.update(quit_if_idle);
            }
            Err(_) => {
                cx.update(quit_if_idle);
            }
        }
    })
    .detach();
}

fn quit_if_idle(cx: &mut App) {
    let keep = SettingsStore::global(cx).read(cx).settings.keep_running;
    if !keep && cx.windows().is_empty() {
        cx.quit();
    }
}

/// Mirrors `Settings::dialog_windows_apps` to `%LOCALAPPDATA%\Arke\dialog-windows-apps.txt` off
/// the UI thread so `arke_dialog.dll` can check it inside host apps.
pub(crate) fn mirror_windows_apps(apps: Vec<String>) {
    spawn_thread("dialog-apps-mirror", move || {
        let Some(path) = platform::dialog::windows_apps_path() else {
            return;
        };
        if apps.is_empty() && !path.exists() {
            return;
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(err) = std::fs::write(&path, windows_apps_text(&apps)) {
            log::warn!("picker: cannot write {}: {err}", path.display());
        }
    });
}

fn app_key(req: &Request) -> String {
    req.app.trim().to_ascii_lowercase()
}

fn display_app_name(app: &str) -> &str {
    let trimmed = app.trim();
    trimmed
        .strip_suffix(".exe")
        .or_else(|| trimmed.strip_suffix(".EXE"))
        .unwrap_or(trimmed)
}

fn mode_title(mode: Mode) -> std::borrow::Cow<'static, str> {
    match mode {
        Mode::Open => t!("picker.open"),
        Mode::Save => t!("picker.save_as"),
        Mode::Folder => t!("picker.select_folder"),
    }
}

fn default_ok_label(req: &Request) -> SharedString {
    if !req.ok_label.trim().is_empty() {
        return req.ok_label.replace('&', "").into();
    }
    match req.mode {
        Mode::Open => t!("picker.open"),
        Mode::Save => t!("picker.save"),
        Mode::Folder => t!("picker.select_folder"),
    }
    .into_owned()
    .into()
}

/// Whether an Open dialog also accepts a folder as an answer (e.g. JetBrains "Open File or
/// Project").
fn takes_folders(req: &Request) -> bool {
    req.mode == Mode::Open && !req.folder_label.trim().is_empty()
}

/// Folder returned by OK in a dual file/folder Open dialog, if any.
pub(crate) fn folder_choice(
    takes: bool,
    sel: &[(PathBuf, bool)],
    typed: &str,
    dir: Option<&Path>,
) -> Option<PathBuf> {
    if !takes {
        return None;
    }
    match sel {
        [(path, true)] => Some(path.clone()),
        [] if typed.trim().is_empty() => dir.map(Path::to_path_buf),
        _ => None,
    }
}

/// Ordered candidate starting folders: per-app pinned folder, then per-app remembered folder (when
/// the app only supplied a default), then the app's own folder.
fn start_folders(pinned: Option<String>, last: Option<String>, req: &Request) -> Vec<String> {
    let mut out: Vec<String> = pinned.into_iter().collect();
    if req.folder_from_app == Some(false) {
        out.extend(last);
    }
    out.extend(req.folder.clone());
    out
}

/// Picks the first candidate directory that exists within [`DIR_PROBE_TIMEOUT`], else home.
async fn resolve_start_dir(candidates: Vec<String>) -> PathBuf {
    let (tx, rx) = flume::bounded(1);
    spawn_thread("picker-start-dir", move || {
        let mut found = None;
        for candidate in candidates {
            let path = PathBuf::from(candidate);
            let check = path.clone();
            let (probe_tx, probe_rx) = flume::bounded(1);
            spawn_thread("picker-dir-stat", move || {
                let _ = probe_tx.send(check.is_dir());
            });
            if probe_rx.recv_timeout(DIR_PROBE_TIMEOUT).unwrap_or(false) {
                found = Some(path);
                break;
            }
        }
        let _ = tx.send(found);
    });
    rx.recv_async()
        .await
        .ok()
        .flatten()
        .unwrap_or_else(home_folder)
}

fn finished_folder(mode: Mode, paths: &[PathBuf], is_folder: bool) -> Option<PathBuf> {
    let first = paths.first()?;
    if mode == Mode::Folder || is_folder {
        Some(first.clone())
    } else {
        first.parent().map(Path::to_path_buf)
    }
}

fn owner_display(owner: isize, cx: &App) -> Option<DisplayId> {
    let monitor = platform::dialog::monitor_of_window(owner)?;
    let target = DisplayId::new(monitor);
    cx.displays()
        .into_iter()
        .any(|d| d.id() == target)
        .then_some(target)
}

fn picker_size(display: Option<DisplayId>, cx: &mut App) -> Size<Pixels> {
    let screen = display
        .and_then(|id| cx.displays().into_iter().find(|d| d.id() == id))
        .or_else(|| cx.primary_display())
        .map_or_else(|| size(px(1920.), px(1080.)), |d| d.bounds().size);
    let kept = SettingsStore::global(cx).read(cx).settings.picker_size;
    picker_size_for(kept, screen)
}

fn picker_size_for(kept: Option<[u16; 2]>, screen: Size<Pixels>) -> Size<Pixels> {
    match kept {
        Some([w, h]) => size(
            px(f32::from(w)).min(screen.width * 0.95).max(px(640.)),
            px(f32::from(h)).min(screen.height * 0.95).max(px(400.)),
        ),
        None => size(
            px(1100.).min(screen.width * 0.7),
            px(700.).min(screen.height * 0.7),
        ),
    }
}

/// Collects unique local folder paths currently open in Arke's normal Explorer windows.
fn open_explorer_folders(cx: &App) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for handle in cx.windows() {
        let Some(ws_handle) = handle.downcast::<Workspace>() else {
            continue;
        };
        let _ = ws_handle.read_with(cx, |ws, cx| {
            if ws.is_picker() {
                return;
            }
            for path in ws.open_folder_paths(cx) {
                if !out
                    .iter()
                    .any(|existing: &PathBuf| arke_core::path::same(existing, &path))
                {
                    out.push(path);
                }
            }
        });
    }
    out
}

fn open_picker_window(
    pipe: File,
    req: Request,
    start_path: PathBuf,
    services: &Services,
    cx: &mut App,
) {
    let (cmd_tx, sync_rx) = spawn_pipe_worker(pipe, req.owner);
    open_picker_window_with_channel(cmd_tx, sync_rx, req, start_path, services, cx);
}

#[expect(
    clippy::too_many_lines,
    reason = "window creation, owner wiring, initial focus, and owner-exit watcher read cleanly together"
)]
fn open_picker_window_with_channel(
    cmd_tx: flume::Sender<ClientMsg>,
    sync_rx: flume::Receiver<DialogSync>,
    req: Request,
    start_path: PathBuf,
    services: &Services,
    cx: &mut App,
) {
    crate::resident::leave();
    let owner = req.owner;
    let display = owner_display(owner, cx);
    let win_size = picker_size(display, cx);
    let window_bounds = WindowBounds::Windowed(Bounds::centered(display, win_size, cx));
    let show_tabs = SettingsStore::global(cx).read(cx).settings.dialog_show_tabs;
    let other_folders: Vec<PathBuf> = if show_tabs {
        open_explorer_folders(cx)
            .into_iter()
            .filter(|p| !arke_core::path::same(p, &start_path))
            .take(MORE_TABS)
            .collect()
    } else {
        Vec::new()
    };
    let services = services.clone();
    let cmd_cell = RefCell::new(Some(cmd_tx));
    let shown_ref = Rc::new(Cell::new(None));
    let shown_ref_inner = Rc::clone(&shown_ref);
    let opened = cx.open_window(
        WindowOptions {
            window_bounds: Some(window_bounds),
            titlebar: Some(TitlebarOptions {
                title: Some(crate::build_info::APP_NAME.into()),
                appears_transparent: true,
                ..Default::default()
            }),
            window_decorations: Some(crate::chrome::DECORATIONS),
            focus: true,
            app_id: window_app_id(),
            display_id: display,
            window_min_size: Some(size(theme::scaled_px(640.), theme::scaled_px(400.))),
            window_background: if theme::mica() {
                gpui::WindowBackgroundAppearance::MicaBackdrop
            } else {
                gpui::WindowBackgroundAppearance::Opaque
            },
            ..Default::default()
        },
        move |window, cx| {
            if let Some(hwnd) = crate::shell::window_ref(window) {
                platform::sys::label_app_window(hwnd);
                shown_ref_inner.set(Some(hwnd));
                if owner != 0 {
                    platform::dialog::set_owner(hwnd, owner);
                    if platform::dialog::owner_is_topmost(owner) {
                        platform::dialog::set_topmost(hwnd, true);
                    }
                }
                bring_to_front(window, None);
                if owner != 0 {
                    spawn_thread("picker-raise", move || {
                        platform::dialog::raise_above_owner(hwnd);
                    });
                }
            }
            let pipe_tx = cmd_cell.borrow_mut().take();
            let initial_name = req.file_name.clone();
            let is_save = req.mode == Mode::Save;
            let placeholder: SharedString = if req.mode == Mode::Folder {
                t!("picker.folder_name")
            } else {
                t!("picker.file_name")
            }
            .into_owned()
            .into();
            let name_input = cx.new(|cx| {
                let mut input = TextInput::new(placeholder, cx).key_stop();
                if !initial_name.is_empty() {
                    input.set_text(initial_name, cx);
                }
                input
            });
            let overwrite_focus = cx.focus_handle();
            let initial_controls = req.controls.clone();
            let mut initial_values = HashMap::new();
            seed_custom_values(&initial_controls, &mut initial_values);
            let session = Rc::new(PickSession {
                filter_ix: Cell::new(req.filter_index.max(1)),
                req,
                pipe_tx: RefCell::new(pipe_tx),
                pending_syncs: Cell::new(0),
                controls: RefCell::new(initial_controls),
                ok_label_override: RefCell::new(None),
                name_input: name_input.clone(),
                filter_open: Cell::new(false),
                customize_open: Cell::new(false),
                custom_values: RefCell::new(initial_values),
                edit_inputs: RefCell::new(HashMap::new()),
                edit_synced: RefCell::new(HashMap::new()),
                edit_subs: RefCell::new(HashMap::new()),
                custom_open: Cell::new(None),
                last_selection: RefCell::new(Vec::new()),
                last_sel_key: Cell::new(None),
                accept_seq: Cell::new(0),
                touched: Cell::new(false),
                error: RefCell::new(None),
                overwrite_target: RefCell::new(None),
                overwrite_focus,
                input_sub: RefCell::new(None),
            });
            cx.new(|cx| {
                let mut ws = Workspace::new(
                    services,
                    start_path,
                    false,
                    None,
                    None,
                    Instant::now(),
                    window,
                    cx,
                );
                let sub =
                    cx.subscribe_in(
                        &name_input,
                        window,
                        |ws, _, event, window, cx| match event {
                            InputEvent::Confirm => accept(ws, window, cx),
                            InputEvent::Cancel => {
                                if let Some(s) = ws.picker()
                                    && s.close_popups()
                                {
                                    cx.notify();
                                    return;
                                }
                                cancel(ws, window);
                            }
                            InputEvent::Changed => {
                                if let Some(s) = ws.picker() {
                                    s.touched.set(true);
                                    s.cancel_pending_accept();
                                    s.error.borrow_mut().take();
                                }
                            }
                        },
                    );
                *session.input_sub.borrow_mut() = Some(sub);
                sync_edit_inputs(&session, window, cx);
                ws.set_picker(Rc::clone(&session), window, cx);
                for folder in other_folders {
                    let at = ws.tab_count();
                    ws.open_tab(folder, at, false, window, cx);
                }
                if is_save {
                    let input = name_input.clone();
                    cx.defer_in(window, move |_, window, cx| {
                        let focus = input.focus_handle(cx);
                        window.focus(&focus, cx);
                        input.update(cx, |state, cx| {
                            let text = state.text().to_owned();
                            let stem = text.rfind('.').filter(|&i| i > 0).unwrap_or(text.len());
                            state.select_range(0..stem, cx);
                        });
                    });
                } else {
                    cx.defer_in(window, |ws, window, cx| {
                        ws.focus_active(window, cx);
                    });
                }
                ws
            })
        },
    );
    let Ok(handle) = opened else {
        log::error!("picker: cannot open GPUI picker window");
        return;
    };
    cx.activate(true);

    // Apply live `DialogSync` snapshots pushed by `arke_dialog.dll` after host COM callbacks.
    cx.spawn(async move |cx| {
        while let Ok(sync) = sync_rx.recv_async().await {
            if handle
                .update(cx, |ws, window, cx| apply_sync(ws, sync, window, cx))
                .is_err()
            {
                break;
            }
        }
    })
    .detach();

    // Watch owner window: if the calling application exits/crashes while its dialog is open,
    // close the orphaned picker automatically.
    if owner != 0 {
        let shown = Rc::clone(&shown_ref);
        cx.spawn(async move |cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                let closed = shown
                    .get()
                    .is_some_and(|hwnd| !platform::dialog::window_exists(hwnd.raw()));
                if closed {
                    break;
                }
                if !platform::dialog::window_exists(owner) {
                    let _ = handle.update(cx, |ws, window, _| cancel(ws, window));
                    break;
                }
            }
        })
        .detach();
    }

    // Background-spawned callers (such as Chromium file dialog helpers) may briefly delay
    // foreground transfer: retry bringing the picker forward until either the picker or another
    // Arke window holds focus.
    cx.spawn(async move |cx| {
        for ms in [50u64, 250, 600] {
            cx.background_executor()
                .timer(Duration::from_millis(ms))
                .await;
            let Some(hwnd) = shown_ref.get() else {
                break;
            };
            if !platform::dialog::window_exists(hwnd.raw())
                || platform::dialog::is_foreground(hwnd)
                || platform::dialog::app_in_foreground()
            {
                break;
            }
            platform::sys::bring_to_front(hwnd, None);
        }
    })
    .detach();
}

fn names_text(paths: &[PathBuf]) -> String {
    let name = |p: &PathBuf| {
        p.file_name()
            .map_or_default(|n| n.to_string_lossy().into_owned())
    };
    match paths {
        [one] => name(one),
        _ => paths
            .iter()
            .map(|p| format!("\"{}\"", name(p)))
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// Parses `"a.txt" "b.txt"` or `a.txt` into individual names.
fn parse_names(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    if !trimmed.contains('"') {
        return if trimmed.is_empty() {
            Vec::new()
        } else {
            vec![trimmed.to_owned()]
        };
    }
    trimmed
        .split('"')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

fn resolve_target(dir: Option<&Path>, name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else {
        dir.map(|d| d.join(name))
    }
}

/// Candidate `.lnk` path for a typed name (so typing `"Projects"` navigates through `Projects.lnk`).
fn typed_shortcut(dir: Option<&Path>, text: &str) -> Option<PathBuf> {
    let text = text.trim();
    if text.is_empty() || text.contains('"') {
        return None;
    }
    let path = resolve_target(dir, text)?;
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
    {
        return Some(path);
    }
    let mut name = path.file_name()?.to_os_string();
    name.push(".lnk");
    Some(path.with_file_name(name))
}

/// Extension appended when saving a name without one: chosen filter's concrete extension first,
/// else caller's `default_ext`, else none.
pub(crate) fn save_ext(spec: &str, default_ext: &str) -> Option<String> {
    first_ext(spec).or_else(|| (!default_ext.is_empty()).then(|| default_ext.to_owned()))
}

/// Appends `.{ext}` to `target`'s file name without replacing an existing dotted tail (e.g.
/// `report 2026.12` + `pdf` -> `report 2026.12.pdf`, never `report 2026.pdf`).
fn append_extension(mut target: PathBuf, ext: &str) -> PathBuf {
    let ext = ext.trim_start_matches('.');
    if ext.is_empty() {
        return target;
    }
    let Some(mut name) = target.file_name().map(std::ffi::OsStr::to_os_string) else {
        return target;
    };
    let tail = format!(".{ext}");
    if name
        .to_string_lossy()
        .to_ascii_lowercase()
        .ends_with(&tail.to_ascii_lowercase())
    {
        return target;
    }
    name.push(tail);
    target.set_file_name(name);
    target
}

/// Applies the proper Save As extension:
/// - If the user left the suggested filename untouched and Windows hid its extension, restores the
///   caller's original extension from `initial_name`.
/// - If the name has no extension—or only a numeric/whitespace dotted segment like `report 2026.12`—
///   appends the active filter's extension (or `default_ext`) without clobbering the stem.
/// - Never doubles an extension that is already present.
pub(crate) fn apply_save_extension(
    target: PathBuf,
    spec: &str,
    default_ext: &str,
    initial_name: &str,
    untouched: bool,
) -> PathBuf {
    let current_ext = target.extension().and_then(|e| e.to_str());
    let has_real_ext = current_ext.is_some_and(|e| {
        !e.is_empty()
            && !e.chars().all(|c| c.is_ascii_digit())
            && !e.chars().any(char::is_whitespace)
    });
    if untouched
        && !has_real_ext
        && let Some(orig_ext) = Path::new(initial_name).extension().and_then(|e| e.to_str())
        && !orig_ext.is_empty()
    {
        return append_extension(target, orig_ext);
    }
    if !has_real_ext && let Some(ext) = save_ext(spec, default_ext) {
        return append_extension(target, &ext);
    }
    target
}

/// Rewrites `name` when the user switches Save file-type filter from `old_spec` to `new_spec`
/// (e.g. `photo.png` -> `photo.jpg`).
pub(crate) fn renamed_for_type(name: &str, old_spec: &str, new_spec: &str) -> Option<String> {
    let to = first_ext(new_spec)?;
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || ext.eq_ignore_ascii_case(&to) {
        return None;
    }
    let matches_old = old_spec
        .split(';')
        .map(str::trim)
        .filter_map(|p| p.strip_prefix("*."))
        .any(|e| e.eq_ignore_ascii_case(ext));
    matches_old.then(|| format!("{stem}.{to}"))
}

/// Validates that every normal component of `target` is legal on Windows filesystems.
pub(crate) fn valid_save_target(target: &Path) -> bool {
    target.components().all(|c| match c {
        Component::Normal(part) => {
            let text = part.to_string_lossy();
            !text.contains([':', '*', '?', '"', '<', '>', '|'])
                && !text.ends_with('.')
                && !text.ends_with(' ')
        }
        _ => true,
    })
}

/// Keeps the filename box synchronized with the active pane's selection.
/// Invoked on pane observation / tab switches rather than inside `render()`.
pub(crate) fn sync_name(ws: &Workspace, s: &PickSession, cx: &mut App) {
    let view = ws.active_view();
    let key = (view.entity_id(), view.read(cx).selection_revision());
    if s.last_sel_key.get() == Some(key) {
        return;
    }
    s.last_sel_key.set(Some(key));
    let sel = view.read(cx).selection_with_kind();
    let want_dirs = s.req.mode == Mode::Folder;
    let wanted: Vec<PathBuf> = sel
        .iter()
        .filter(|(_, is_dir)| *is_dir == want_dirs)
        .map(|(path, _)| path.clone())
        .collect();
    if takes_folders(&s.req)
        && matches!(sel.as_slice(), [(_, true)])
        && !s.last_selection.borrow().is_empty()
    {
        s.last_selection.borrow_mut().clear();
        s.name_input.update(cx, |input, cx| input.set_text("", cx));
        return;
    }
    if wanted.is_empty() || *s.last_selection.borrow() == wanted {
        return;
    }
    // Save mode keeps the caller's suggested filename until the user actually clicks/selects a file.
    if s.req.mode == Mode::Save && !s.touched.get() && s.last_selection.borrow().is_empty() {
        // First non-empty file selection in Explorer means the user explicitly selected a file.
        s.touched.set(true);
    }
    s.last_selection.borrow_mut().clone_from(&wanted);
    s.error.borrow_mut().take();
    let text = names_text(&wanted);
    s.name_input
        .update(cx, |input, cx| input.set_text(text, cx));
}

/// Completes the picker session with `paths`, updates remembered folder, and closes the window.
fn finish(
    ws: &mut Workspace,
    paths: Vec<PathBuf>,
    is_folder: bool,
    window: &mut Window,
    cx: &mut App,
) {
    if let Some(session) = ws.picker() {
        session.cancel_pending_accept();
        let key = app_key(&session.req);
        if let Some(dir) =
            finished_folder(session.req.mode, &paths, is_folder).filter(|_| !key.is_empty())
        {
            let folder = dir.display().to_string();
            SettingsStore::global(cx).update(cx, |store, cx| {
                store.update(
                    |st| {
                        st.dialog_last_folders.insert(key, folder);
                    },
                    cx,
                );
            });
        }
        let control_values: Vec<(u32, CustomValue)> = collect_control_values(session, cx);
        session.answer(Response {
            ok: true,
            paths: paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            filter_index: session.filter_ix.get(),
            windows: false,
            control_values,
        });
    }
    window.remove_window();
}

/// Collects the latest value of every active `IFileDialogCustomize` control before finishing.
fn collect_control_values(session: &PickSession, cx: &App) -> Vec<(u32, CustomValue)> {
    let controls = session.controls.borrow();
    let vals = session.custom_values.borrow();
    let edits = session.edit_inputs.borrow();
    controls
        .iter()
        .filter_map(|ctrl| match &ctrl.kind {
            CustomControlKind::Edit { .. } => {
                let text = edits
                    .get(&ctrl.id)
                    .map(|input| input.read(cx).committed_text())
                    .or_else(|| match vals.get(&ctrl.id) {
                        Some(CustomValue::Text(s)) => Some(s.clone()),
                        _ => None,
                    })?;
                Some((ctrl.id, CustomValue::Text(text)))
            }
            CustomControlKind::Select { .. }
            | CustomControlKind::OpenDropDown { .. }
            | CustomControlKind::Check { .. } => vals.get(&ctrl.id).cloned().map(|v| (ctrl.id, v)),
            CustomControlKind::Text => None,
        })
        .collect()
}

/// Cancels the picker session and closes its window.
pub(crate) fn cancel(ws: &mut Workspace, window: &mut Window) {
    if let Some(session) = ws.picker() {
        session.cancel_pending_accept();
        session.answer(Response {
            ok: false,
            paths: Vec::new(),
            filter_index: session.filter_ix.get(),
            windows: false,
            control_values: Vec::new(),
        });
    }
    window.remove_window();
}

/// Handles `ExplorerEvent::PickFiles` (double-click or Enter on the list).
pub(crate) fn picked(
    ws: &mut Workspace,
    paths: Vec<PathBuf>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(session) = ws.picker().cloned() else {
        return;
    };
    if paths.is_empty() {
        accept(ws, window, cx);
        return;
    }
    if paths.iter().any(|p| arke_core::site::off_disk(p)) {
        set_error(&session, t!("picker.choose_folder_first"), cx);
        return;
    }
    match session.req.mode {
        Mode::Folder => {}
        Mode::Open => {
            let chosen = if session.req.multi {
                paths
            } else {
                paths.into_iter().take(1).collect()
            };
            finish(ws, chosen, false, window, cx);
        }
        Mode::Save => {
            if let Some(path) = paths.into_iter().next() {
                let name = path
                    .file_name()
                    .map_or_default(|n| n.to_string_lossy().into_owned());
                session
                    .name_input
                    .update(cx, |input, cx| input.set_text(name, cx));
                accept(ws, window, cx);
            }
        }
    }
}

/// Snapshot of picker UI state validated on a background thread so slow/offline SMB shares never
/// block the GPUI UI thread.
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors the distinct COM picker validation flags"
)]
struct AcceptQuery {
    mode: Mode,
    multi: bool,
    takes_folders: bool,
    file_must_exist: bool,
    overwrite_prompt: bool,
    spec: String,
    default_ext: String,
    initial_name: String,
    untouched: bool,
    dir: Option<PathBuf>,
    trimmed: String,
    sel: Vec<(PathBuf, bool)>,
}

#[derive(Debug, PartialEq, Eq)]
enum AcceptError {
    ChooseFolderFirst,
    FileNotFound,
    InvalidName,
}

#[derive(Debug, PartialEq, Eq)]
enum AcceptOutcome {
    Finish {
        paths: Vec<PathBuf>,
        is_folder: bool,
    },
    Navigate(PathBuf),
    AskOverwrite(PathBuf),
    Error(AcceptError),
    Noop,
}

/// Validates and resolves an Open / Save / Folder accept request off the UI thread.
fn resolve_accept_query(
    q: &AcceptQuery,
    shortcut: &dyn Fn(&Path) -> Option<(PathBuf, bool)>,
) -> AcceptOutcome {
    let local_dir = q.dir.as_deref().filter(|p| !arke_core::site::off_disk(p));
    if q.mode != Mode::Folder
        && let Some(link) = typed_shortcut(local_dir, &q.trimmed)
        && link.is_file()
        && let Some((target, true)) = shortcut(&link)
    {
        return AcceptOutcome::Navigate(target);
    }
    match q.mode {
        Mode::Folder => resolve_accept_folder(q, local_dir),
        Mode::Open => resolve_accept_open(q, local_dir),
        Mode::Save => resolve_accept_save(q, local_dir),
    }
}

fn resolve_accept_folder(q: &AcceptQuery, local_dir: Option<&Path>) -> AcceptOutcome {
    let chosen = match q.sel.as_slice() {
        [(path, true)] if !arke_core::site::off_disk(path) => Some(path.clone()),
        _ => resolve_target(local_dir, &q.trimmed)
            .filter(|p| !q.trimmed.is_empty() && !arke_core::site::off_disk(p) && p.is_dir())
            .or_else(|| local_dir.map(Path::to_path_buf)),
    };
    match chosen {
        Some(path) => AcceptOutcome::Finish {
            paths: vec![path],
            is_folder: true,
        },
        None => AcceptOutcome::Error(AcceptError::ChooseFolderFirst),
    }
}

fn resolve_accept_open(q: &AcceptQuery, local_dir: Option<&Path>) -> AcceptOutcome {
    if let Some(folder) = folder_choice(q.takes_folders, &q.sel, &q.trimmed, local_dir)
        && !arke_core::site::off_disk(&folder)
    {
        return AcceptOutcome::Finish {
            paths: vec![folder],
            is_folder: true,
        };
    }
    let selected_files: Vec<PathBuf> = q
        .sel
        .iter()
        .filter(|(p, is_dir)| !*is_dir && !arke_core::site::off_disk(p))
        .map(|(path, _)| path.clone())
        .collect();
    if !selected_files.is_empty() && q.trimmed == names_text(&selected_files) {
        let paths = if q.multi {
            selected_files
        } else {
            selected_files.into_iter().take(1).collect()
        };
        return AcceptOutcome::Finish {
            paths,
            is_folder: false,
        };
    }
    let names = parse_names(&q.trimmed);
    if names.is_empty() {
        return match q.sel.as_slice() {
            [(path, true)] => AcceptOutcome::Navigate(path.clone()),
            _ => AcceptOutcome::Noop,
        };
    }
    let targets: Vec<PathBuf> = names
        .iter()
        .filter_map(|name| resolve_target(local_dir, name))
        .filter(|p| !arke_core::site::off_disk(p))
        .collect();
    if targets.is_empty() && local_dir.is_none() {
        return AcceptOutcome::Error(AcceptError::ChooseFolderFirst);
    }
    if let [one] = targets.as_slice()
        && one.is_dir()
    {
        return AcceptOutcome::Navigate(one.clone());
    }
    if targets.is_empty() || (q.file_must_exist && targets.iter().any(|p| !p.is_file())) {
        return AcceptOutcome::Error(AcceptError::FileNotFound);
    }
    let paths = if q.multi {
        targets
    } else {
        targets.into_iter().take(1).collect()
    };
    AcceptOutcome::Finish {
        paths,
        is_folder: false,
    }
}

fn resolve_accept_save(q: &AcceptQuery, local_dir: Option<&Path>) -> AcceptOutcome {
    if q.trimmed.is_empty() {
        return AcceptOutcome::Noop;
    }
    let Some(target) =
        resolve_target(local_dir, &q.trimmed).filter(|p| !arke_core::site::off_disk(p))
    else {
        return AcceptOutcome::Error(AcceptError::ChooseFolderFirst);
    };
    if target.is_dir() {
        return AcceptOutcome::Navigate(target);
    }
    if !valid_save_target(&target) {
        return AcceptOutcome::Error(AcceptError::InvalidName);
    }
    let target = apply_save_extension(
        target,
        &q.spec,
        &q.default_ext,
        &q.initial_name,
        q.untouched,
    );
    if q.overwrite_prompt && target.exists() {
        return AcceptOutcome::AskOverwrite(target);
    }
    AcceptOutcome::Finish {
        paths: vec![target],
        is_folder: false,
    }
}

/// Handles OK button click or Enter in the filename box (all filesystem checks run off the UI
/// thread, guarded by `accept_seq` so rapid clicks or edits cancel stale work).
pub(crate) fn accept(ws: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(session) = ws.picker().cloned() else {
        return;
    };
    session.close_popups();
    session.cancel_pending_accept();
    let seq = session.accept_seq.get();
    let view = ws.active_view().read(cx);
    let query = AcceptQuery {
        mode: session.req.mode,
        multi: session.req.multi,
        takes_folders: takes_folders(&session.req),
        file_must_exist: session.req.file_must_exist,
        overwrite_prompt: session.req.overwrite_prompt,
        spec: session.patterns(),
        default_ext: session.req.default_ext.clone(),
        initial_name: session.req.file_name.clone(),
        untouched: !session.touched.get(),
        dir: view.display_path().map(Path::to_path_buf),
        trimmed: session
            .name_input
            .read(cx)
            .committed_text()
            .trim()
            .to_owned(),
        sel: view.selection_with_kind(),
    };
    let shell = Arc::clone(&view.services.shell);
    let (tx, rx) = flume::bounded(1);
    spawn_thread("picker-accept", move || {
        let outcome = resolve_accept_query(&query, &|p| shell.shortcut_target(p));
        let _ = tx.send(outcome);
    });
    cx.spawn_in(window, async move |ws, cx| {
        let Ok(outcome) = rx.recv_async().await else {
            return;
        };
        let _ = ws.update_in(cx, |ws, window, cx| {
            let Some(session) = ws.picker().cloned() else {
                return;
            };
            if session.accept_seq.get() != seq {
                return;
            }
            match outcome {
                AcceptOutcome::Finish { paths, is_folder } => {
                    finish(ws, paths, is_folder, window, cx);
                }
                AcceptOutcome::Navigate(to) => navigate_picker(ws, to, cx),
                AcceptOutcome::AskOverwrite(target) => {
                    *session.overwrite_target.borrow_mut() = Some(target);
                    window.focus(&session.overwrite_focus, cx);
                    cx.notify();
                }
                AcceptOutcome::Error(err) => {
                    let msg = match err {
                        AcceptError::ChooseFolderFirst => t!("picker.choose_folder_first"),
                        AcceptError::FileNotFound => t!("picker.file_not_found"),
                        AcceptError::InvalidName => t!("picker.invalid_name"),
                    };
                    set_error(&session, msg, cx);
                }
                AcceptOutcome::Noop => {}
            }
        });
    })
    .detach();
}

fn navigate_picker(ws: &mut Workspace, to: PathBuf, cx: &mut Context<Workspace>) {
    let view = ws.active_view().clone();
    view.update(cx, |e, cx| e.navigate(to, NavKind::New, cx));
    if let Some(session) = ws.picker() {
        session.cancel_pending_accept();
        session
            .name_input
            .update(cx, |input, cx| input.set_text("", cx));
        session.error.borrow_mut().take();
    }
    cx.notify();
}

fn set_error(session: &PickSession, message: impl Into<String>, cx: &mut Context<Workspace>) {
    *session.error.borrow_mut() = Some(message.into());
    cx.notify();
}

/// Switches the active file-type filter (1-based index), updates all panes in the picker window,
/// and swaps a matching Save extension in the filename box.
fn select_filter(ws: &mut Workspace, new_ix: u32, cx: &mut Context<Workspace>) {
    let Some(session) = ws.picker().cloned() else {
        return;
    };
    let old_spec = session.patterns();
    session.filter_ix.set(new_ix);
    session.cancel_pending_accept();
    session.close_popups();
    let new_spec = session.patterns();
    if session.req.mode == Mode::Save {
        let current = session.name_input.read(cx).committed_text();
        if let Some(updated) = renamed_for_type(&current, &old_spec, &new_spec) {
            session
                .name_input
                .update(cx, |input, cx| input.set_text(updated, cx));
        }
    }
    let filter = session.picker_filter();
    ws.apply_picker_filter(filter, cx);
    session.send_live(ClientMsg::TypeChanged {
        filter_index: new_ix,
    });
    cx.notify();
}

/// Remembers `app` in `Settings::dialog_windows_apps` and immediately delegates this dialog to
/// Windows' own `comdlg32.dll` dialog.
fn use_windows_dialog(ws: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(session) = ws.picker().cloned() else {
        return;
    };
    let key = app_key(&session.req);
    if !key.is_empty() {
        SettingsStore::global(cx).update(cx, |store, cx| {
            store.update(
                |st| {
                    if !st
                        .dialog_windows_apps
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(&key))
                    {
                        st.dialog_windows_apps.push(key.clone());
                        st.dialog_windows_apps.sort();
                    }
                },
                cx,
            );
        });
    }
    session.cancel_pending_accept();
    session.answer(Response {
        ok: false,
        paths: Vec::new(),
        filter_index: session.filter_ix.get(),
        windows: true,
        control_values: Vec::new(),
    });
    window.remove_window();
}

/// Computes the primary button label for the current selection (switches to `req.folder_label`
/// for dual file/folder Open dialogs when a folder is selected, or the active `OpenDropDown`
/// choice when the host app uses `EnableOpenDropDown`).
fn current_ok_label(ws: &Workspace, session: &PickSession, cx: &App) -> SharedString {
    if takes_folders(&session.req) {
        let sel = ws.active_view().read(cx).selection_with_kind();
        let typed = session.name_input.read(cx).committed_text();
        let dir = ws.active_view().read(cx).display_path();
        if folder_choice(true, &sel, &typed, dir).is_some() {
            return session.req.folder_label.replace('&', "").into();
        }
    }
    if let Some(label) = active_open_dropdown_label(session) {
        return label.into();
    }
    if let Some(overridden) = session.ok_label_override.borrow().as_ref() {
        return overridden.replace('&', "").into();
    }
    default_ok_label(&session.req)
}

fn active_open_dropdown_label(session: &PickSession) -> Option<String> {
    let controls = session.controls.borrow();
    let vals = session.custom_values.borrow();
    controls.iter().find_map(|ctrl| {
        let CustomControlKind::OpenDropDown { items, selected } = &ctrl.kind else {
            return None;
        };
        let active = match vals.get(&ctrl.id) {
            Some(CustomValue::Int(id)) => Some(*id),
            _ => *selected,
        }
        .or_else(|| items.first().map(|o| o.id))?;
        items
            .iter()
            .find(|o| o.id == active)
            .map(|o| o.label.clone())
            .filter(|lbl| !lbl.is_empty())
    })
}

/// Maximum width for picker dropdown menus so they hug normal options snugly while capping
/// outliers (like Chrome's 30+ extension `Custom Files`) with ellipsis + tooltip.
fn dropdown_max_width(window: &Window) -> Pixels {
    (window.viewport_size().width - theme::s_32())
        .min(theme::scaled_px(340.))
        .max(theme::scaled_px(180.))
}

/// Renders the dedicated full-width Dialog header (mode icon, title, drag strip, live Customize
/// Dialog popover button, and window caption buttons).
pub(crate) fn render_header(
    ws: &Workspace,
    window: &Window,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    let session = Rc::clone(ws.picker()?);
    let mode_icon = match session.req.mode {
        Mode::Folder => Icon::Folder,
        Mode::Open | Mode::Save => Icon::Open,
    };
    let title: SharedString = session.window_title().into();
    let customize_open = session.customize_open.get();
    let customize_label: SharedString = t!("picker.customize").into_owned().into();
    let customize_btn = IconButton::new(
        "picker-customize-btn",
        Icon::Settings,
        customize_label.clone(),
    )
    .size(IconButtonSize::Medium)
    .selected(customize_open)
    .key_stop()
    .tooltip(tooltip(customize_label))
    .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
        if let Some(s) = ws.picker() {
            let next = !s.customize_open.get();
            s.close_popups();
            s.customize_open.set(next);
            cx.notify();
        }
    }));
    let customize_menu = customize_open.then(|| render_customize_popover(cx));
    let customize = div()
        .relative()
        .flex_none()
        .child(customize_btn)
        .children(customize_menu);

    Some(
        div()
            .id("picker-header")
            .debug_selector(|| "picker-header".to_owned())
            .flex()
            .flex_none()
            .items_center()
            .h(theme::h_bar())
            .pl(theme::s_12())
            .pr(theme::s_8())
            .gap(theme::s_8())
            .child(
                div()
                    .id("picker-header-title")
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(theme::s_8())
                    .h_full()
                    .caption_area(gpui::WindowControlArea::Drag)
                    .child(
                        svg()
                            .path(mode_icon.path())
                            .size(theme::icon())
                            .flex_none()
                            .text_color(theme::text_muted()),
                    )
                    .child(
                        div()
                            .text_size(theme::fs_14())
                            .font_weight(theme::FW_STRONG)
                            .text_color(theme::text())
                            .child(title),
                    ),
            )
            .child(
                div()
                    .id("picker-header-drag")
                    .flex_1()
                    .min_w(theme::s_16())
                    .h_full()
                    .caption_area(gpui::WindowControlArea::Drag),
            )
            .child(customize)
            .child(crate::explorer::caption_buttons(window))
            .into_any_element(),
    )
}

/// Floating popover inside the Dialog header allowing instant toggles of Dialog UI parts.
fn render_customize_popover(cx: &mut Context<Workspace>) -> AnyElement {
    let settings = SettingsStore::global(cx).read(cx).settings.clone();
    let opt = |id: &'static str,
               label: SharedString,
               checked: bool,
               apply: fn(&mut crate::settings::Settings, bool)| {
        Checkbox::new(id, label, checked)
            .key_stop()
            .on_toggle(move |want: bool, _, cx| {
                SettingsStore::global(cx).update(cx, |store, cx| {
                    store.update(|st| apply(st, want), cx);
                });
            })
            .into_any_element()
    };
    let panel = div()
        .id("picker-customize-menu")
        .debug_selector(|| "picker-customize-menu".to_owned())
        .occlude()
        .min_w(theme::scaled_px(240.))
        .p(theme::s_12())
        .flex()
        .flex_col()
        .gap(theme::s_8())
        .rounded(theme::r_12())
        .bg(theme::overlay())
        .border_1()
        .border_color(theme::line())
        .shadow(theme::elev_menu())
        .ui_font()
        .text_size(theme::fs_13())
        .text_color(theme::text())
        .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down_out(cx.listener(|ws, _: &MouseDownEvent, _, cx| {
            if let Some(s) = ws.picker()
                && s.customize_open.replace(false)
            {
                cx.notify();
            }
        }))
        .child(
            div()
                .text_size(theme::fs_12())
                .font_weight(theme::FW_STRONG)
                .text_color(theme::text_muted())
                .pb(theme::s_2())
                .child(t!("picker.customize").into_owned()),
        )
        .child(opt(
            "picker-opt-sidebar",
            t!("picker.opt_sidebar").into_owned().into(),
            settings.dialog_show_sidebar,
            |st, v| st.dialog_show_sidebar = v,
        ))
        .child(opt(
            "picker-opt-tabs",
            t!("picker.opt_tabs").into_owned().into(),
            settings.dialog_show_tabs,
            |st, v| st.dialog_show_tabs = v,
        ))
        .child(opt(
            "picker-opt-toolbar",
            t!("picker.opt_full_toolbar").into_owned().into(),
            settings.dialog_full_toolbar,
            |st, v| st.dialog_full_toolbar = v,
        ))
        .child(opt(
            "picker-opt-preview",
            t!("picker.opt_preview").into_owned().into(),
            settings.dialog_preview_pane,
            |st, v| st.dialog_preview_pane = v,
        ));
    div()
        .absolute()
        .top(theme::h_ctl_sm() + theme::s_4())
        .right_0()
        .child(
            deferred(
                anchored()
                    .anchor(gpui::Anchor::TopRight)
                    .snap_to_window_with_margin(theme::s_8())
                    .child(panel),
            )
            .with_priority(2),
        )
        .into_any_element()
}

/// Renders the full-width two-row Dialog footer (optional error banner, optional app custom
/// controls, filename + file-type filter row, and bottom utilities + primary/cancel action row).
#[expect(
    clippy::too_many_lines,
    reason = "cohesive two-row dialog footer with filter dropdown, per-app actions, and OK/Cancel"
)]
pub(crate) fn render_bar(
    ws: &Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    let session = Rc::clone(ws.picker()?);
    let app_id = app_key(&session.req);
    let app_label = display_app_name(&session.req.app).to_owned();
    let current_dir = ws
        .active_view()
        .read(cx)
        .display_path()
        .map(Path::to_path_buf);
    let pinned_here = if app_id.is_empty() {
        false
    } else {
        let pinned = SettingsStore::global(cx)
            .read(cx)
            .settings
            .dialog_folders
            .get(&app_id)
            .cloned();
        matches!((pinned, &current_dir), (Some(p), Some(d)) if arke_core::path::same(Path::new(&p), d))
    };

    let pin_el = (!app_id.is_empty()).then(|| {
        let tip: SharedString = if pinned_here {
            t!("picker.unpin_folder", app = app_label.as_str())
        } else {
            t!("picker.pin_folder", app = app_label.as_str())
        }
        .into_owned()
        .into();
        let key = app_id.clone();
        let dir = current_dir.clone();
        IconButton::new("picker-pin-folder", Icon::Pin, tip.clone())
            .size(IconButtonSize::Medium)
            .quiet()
            .selected(pinned_here)
            .key_stop()
            .tooltip(tooltip(tip))
            .on_click(move |_: &ClickEvent, _, cx| {
                let key = key.clone();
                let dir = dir.clone();
                SettingsStore::global(cx).update(cx, |store, cx| {
                    store.update(
                        |st| {
                            if pinned_here {
                                st.dialog_folders.remove(&key);
                            } else if let Some(path) = dir {
                                st.dialog_folders.insert(key, path.display().to_string());
                            }
                        },
                        cx,
                    );
                });
            })
            .into_any_element()
    });

    let windows_el = (!app_id.is_empty()).then(|| {
        let tip: SharedString = t!("picker.use_windows_dialog", app = app_label.as_str())
            .into_owned()
            .into();
        IconButton::new("picker-use-windows", Icon::Explorer, tip.clone())
            .size(IconButtonSize::Medium)
            .quiet()
            .key_stop()
            .tooltip(tooltip(tip))
            .on_click(cx.listener(|ws, _: &ClickEvent, window, cx| {
                use_windows_dialog(ws, window, cx);
            }))
            .into_any_element()
    });

    let max_menu_w = dropdown_max_width(window);
    let filter_el =
        (session.req.mode != Mode::Folder && !session.req.filters.is_empty()).then(|| {
            let active_ix = session.filter_ix.get().max(1);
            let current = session
                .req
                .filters
                .get(active_ix.saturating_sub(1) as usize)
                .or_else(|| session.req.filters.first());
            let label: SharedString = current.map_or_else(
                || t!("picker.file_type").into_owned().into(),
                |f| format_filter_label(&f.name, &f.spec).into(),
            );
            let trigger_tip: SharedString = current.map_or_else(
                || t!("picker.file_type").into_owned().into(),
                |f| format_filter_tooltip(&f.name, &f.spec).into(),
            );
            let open = session.filter_open.get();
            let trigger = Button::new("picker-filter-trigger", label)
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Regular)
                .key_stop()
                .max_w(theme::scaled_px(260.))
                .tooltip(tooltip(trigger_tip))
                .on_click(cx.listener(|ws, _: &ClickEvent, _, cx| {
                    if let Some(s) = ws.picker() {
                        let next = !s.filter_open.get();
                        s.close_popups();
                        s.filter_open.set(next);
                        cx.notify();
                    }
                }));

            let menu = open.then(|| {
                let real_count = session
                    .req
                    .filters
                    .iter()
                    .filter(|f| !is_filter_separator(&f.name, &f.spec))
                    .count();
                let mut pos = 0usize;
                let options: Vec<AnyElement> = session
                    .req
                    .filters
                    .iter()
                    .enumerate()
                    .map(|(i, f)| {
                        if is_filter_separator(&f.name, &f.spec) {
                            return dropdown_divider().into_any_element();
                        }
                        let row_pos = pos;
                        pos += 1;
                        let ix = u32::try_from(i + 1).unwrap_or(1);
                        let selected = ix == active_ix;
                        let text: SharedString = format_filter_label(&f.name, &f.spec).into();
                        let opt_tip: SharedString = format_filter_tooltip(&f.name, &f.spec).into();
                        DropdownOption::new(("picker-filter-opt", i), text)
                            .selected(selected)
                            .position(row_pos, real_count)
                            .tooltip(tooltip(opt_tip))
                            .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                                select_filter(ws, ix, cx);
                            }))
                            .into_any_element()
                    })
                    .collect();
                let list = Dropdown::new("picker-filter-menu", real_count)
                    .label(t!("picker.file_type").into_owned())
                    .scrolls(real_count > 8)
                    .max_h(theme::scaled_px(280.))
                    .max_w(max_menu_w)
                    .children(options)
                    .into_div()
                    .on_mouse_down_out(cx.listener(|ws, _: &MouseDownEvent, _, cx| {
                        if let Some(s) = ws.picker()
                            && s.filter_open.replace(false)
                        {
                            cx.notify();
                        }
                    }));
                div()
                    .absolute()
                    .bottom(theme::h_ctl() + theme::s_4())
                    .right_0()
                    .child(
                        deferred(
                            anchored()
                                .anchor(gpui::Anchor::BottomRight)
                                .snap_to_window_with_margin(theme::s_8())
                                .child(list),
                        )
                        .with_priority(2),
                    )
                    .into_any_element()
            });

            div()
                .relative()
                .flex_none()
                .child(trigger)
                .children(menu)
                .into_any_element()
        });

    let ok_text = current_ok_label(ws, &session, cx);
    let cancel_text: SharedString = t!("picker.cancel").into_owned().into();
    let name_label: SharedString = if session.req.mode == Mode::Folder {
        t!("picker.folder_name")
    } else {
        t!("picker.file_name")
    }
    .into_owned()
    .into();
    let error_line = session.error.borrow().clone().map(|msg| {
        use crate::a11y::A11yExt as _;
        div()
            .id("picker-error")
            .a11y_live(gpui::Role::Alert, msg.clone())
            .flex()
            .items_center()
            .gap(theme::s_6())
            .text_size(theme::fs_12())
            .text_color(theme::danger())
            .px(theme::s_4())
            .child(crate::assets::tinted(
                Icon::Warning,
                theme::icon_sm(),
                theme::danger(),
            ))
            .child(msg)
    });

    let name_box = field(&session.name_input, window, cx).flex_1().min_w_0();
    let custom_row = render_custom_controls(&session, window, max_menu_w, cx);
    let open_dropdown_el = render_open_dropdown(&session, max_menu_w, cx);

    let input_row = div()
        .flex()
        .items_center()
        .gap(theme::s_8())
        .child(
            div()
                .flex_none()
                .text_size(theme::fs_13())
                .text_color(theme::text_muted())
                .child(name_label),
        )
        .child(name_box)
        .children(filter_el);

    let ok_group = div()
        .flex()
        .flex_none()
        .items_center()
        .gap(theme::s_2())
        .child(
            Button::new("picker-ok", ok_text)
                .variant(ButtonVariant::Primary)
                .size(ButtonSize::Regular)
                .min_w(theme::scaled_px(96.))
                .key_stop()
                .on_click(cx.listener(|ws, _: &ClickEvent, window, cx| {
                    accept(ws, window, cx);
                })),
        )
        .children(open_dropdown_el);

    let action_row = div()
        .flex()
        .items_center()
        .gap(theme::s_8())
        .children(pin_el)
        .children(windows_el)
        .child(div().flex_1())
        .child(ok_group)
        .child(
            Button::new("picker-cancel", cancel_text)
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Regular)
                .min_w(theme::scaled_px(88.))
                .key_stop()
                .on_click(cx.listener(|ws, _: &ClickEvent, window, _| {
                    cancel(ws, window);
                })),
        );

    let bar = div()
        .id("picker-bar")
        .debug_selector(|| "picker-bar".to_owned())
        .flex()
        .flex_none()
        .flex_col()
        .gap(theme::s_8())
        .px(theme::s_16())
        .py(theme::s_12())
        .bg(theme::frame())
        .border_t_1()
        .border_color(theme::line())
        .children(error_line)
        .children(custom_row)
        .child(input_row)
        .child(action_row)
        .into_any_element();
    Some(bar)
}

/// Shared floating dropdown list for `Select` and `OpenDropDown` custom controls.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper factoring out shared dropdown construction for Select and OpenDropDown"
)]
fn render_custom_option_menu(
    menu_id: gpui::ElementId,
    opt_prefix: &'static str,
    ctrl_id: u32,
    label: SharedString,
    items: &[CustomOption],
    active: Option<u32>,
    bottom: Pixels,
    anchor: gpui::Anchor,
    max_menu_w: Pixels,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let id_usize = ctrl_id as usize;
    let count = items.len();
    let options: Vec<AnyElement> = items
        .iter()
        .enumerate()
        .map(|(ix, opt)| {
            let opt_id = opt.id;
            let is_selected = active == Some(opt_id);
            let tip: SharedString = opt.label.clone().into();
            DropdownOption::new(
                (opt_prefix, id_usize.saturating_mul(1024) + ix),
                opt.label.clone(),
            )
            .selected(is_selected)
            .position(ix, count)
            .tooltip(tooltip(tip))
            .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
                if let Some(s) = ws.picker() {
                    let val = CustomValue::Int(opt_id);
                    s.custom_values.borrow_mut().insert(ctrl_id, val.clone());
                    s.custom_open.set(None);
                    s.send_live(ClientMsg::ControlChanged {
                        id: ctrl_id,
                        value: val,
                    });
                    cx.notify();
                }
            }))
            .into_any_element()
        })
        .collect();
    let list = Dropdown::new(menu_id, count)
        .label(label)
        .scrolls(count > 8)
        .max_h(theme::scaled_px(240.))
        .max_w(max_menu_w)
        .children(options)
        .into_div()
        .on_mouse_down_out(cx.listener(move |ws, _: &MouseDownEvent, _, cx| {
            if let Some(s) = ws.picker()
                && s.custom_open.get() == Some(ctrl_id)
            {
                s.custom_open.set(None);
                cx.notify();
            }
        }));
    let align_right = matches!(anchor, gpui::Anchor::BottomRight | gpui::Anchor::TopRight);
    div()
        .absolute()
        .bottom(bottom)
        .when(align_right, gpui::Styled::right_0)
        .when(!align_right, gpui::Styled::left_0)
        .child(
            deferred(
                anchored()
                    .anchor(anchor)
                    .snap_to_window_with_margin(theme::s_8())
                    .child(list),
            )
            .with_priority(2),
        )
        .into_any_element()
}

/// Renders the split dropdown chevron beside `#picker-ok` when the host app enabled
/// `IFileDialogCustomize::EnableOpenDropDown`.
fn render_open_dropdown(
    session: &PickSession,
    max_menu_w: Pixels,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    let controls = session.controls.borrow().clone();
    let ctrl = controls
        .into_iter()
        .find(|c| matches!(c.kind, CustomControlKind::OpenDropDown { .. }))?;
    let CustomControlKind::OpenDropDown { items, selected } = ctrl.kind else {
        return None;
    };
    if items.is_empty() {
        return None;
    }
    let ctrl_id = ctrl.id;
    let current_val = match session.custom_values.borrow().get(&ctrl_id) {
        Some(CustomValue::Int(v)) => Some(*v),
        _ => None,
    };
    let active = current_val
        .or(selected)
        .or_else(|| items.first().map(|o| o.id));
    let is_open = session.custom_open.get() == Some(ctrl_id);
    let trigger = IconButton::new("picker-open-dropdown", Icon::More, t!("menu.more_options"))
        .size(IconButtonSize::Medium)
        .disabled(!ctrl.enabled)
        .key_stop()
        .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
            if let Some(s) = ws.picker() {
                let next = if s.custom_open.get() == Some(ctrl_id) {
                    None
                } else {
                    Some(ctrl_id)
                };
                s.close_popups();
                s.custom_open.set(next);
                if next.is_some() {
                    s.send_live(ClientMsg::ControlActivating { id: ctrl_id });
                }
                cx.notify();
            }
        }));
    let menu = is_open.then(|| {
        render_custom_option_menu(
            "picker-open-drop-menu".into(),
            "picker-open-drop-opt",
            ctrl_id,
            default_ok_label(&session.req),
            &items,
            active,
            theme::h_ctl() + theme::s_4(),
            gpui::Anchor::BottomRight,
            max_menu_w,
            cx,
        )
    });
    Some(
        div()
            .relative()
            .flex_none()
            .child(trigger)
            .children(menu)
            .into_any_element(),
    )
}

/// Renders app-supplied `IFileDialogCustomize` controls (combo boxes, radio lists, checkboxes,
/// edit boxes, and static labels) in a compact row above the primary picker inputs.
fn render_custom_controls(
    session: &PickSession,
    window: &Window,
    max_menu_w: Pixels,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    let controls = session.controls.borrow().clone();
    let values = session.custom_values.borrow().clone();
    let edits = session.edit_inputs.borrow().clone();
    let open_id = session.custom_open.get();
    let elems: Vec<AnyElement> = controls
        .iter()
        .filter_map(|ctrl| {
            render_one_custom_control(
                ctrl,
                values.get(&ctrl.id),
                edits.get(&ctrl.id),
                open_id,
                max_menu_w,
                window,
                cx,
            )
        })
        .collect();
    if elems.is_empty() {
        return None;
    }
    Some(
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(theme::s_12())
            .children(elems)
            .into_any_element(),
    )
}

fn render_one_custom_control(
    ctrl: &CustomControl,
    current_val: Option<&CustomValue>,
    edit_input: Option<&Entity<TextInput>>,
    open_id: Option<u32>,
    max_menu_w: Pixels,
    window: &Window,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    let ctrl_id = ctrl.id;
    let id_usize = ctrl_id as usize;
    let current_int = match current_val {
        Some(CustomValue::Int(v)) => Some(*v),
        _ => None,
    };
    match &ctrl.kind {
        CustomControlKind::Check { checked } => {
            let is_checked = current_int.map_or(*checked, |v| v != 0);
            let ws = cx.entity().downgrade();
            Some(
                Checkbox::new(
                    ("picker-custom-chk", id_usize),
                    ctrl.label.clone(),
                    is_checked,
                )
                .disabled(!ctrl.enabled)
                .key_stop()
                .on_toggle(move |want: bool, _, cx| {
                    let _ = ws.update(cx, |ws, cx| {
                        if let Some(s) = ws.picker() {
                            let val = CustomValue::Int(u32::from(want));
                            s.custom_values.borrow_mut().insert(ctrl_id, val.clone());
                            s.send_live(ClientMsg::ControlChanged {
                                id: ctrl_id,
                                value: val,
                            });
                            cx.notify();
                        }
                    });
                })
                .into_any_element(),
            )
        }
        CustomControlKind::Select { items, selected } => Some(render_custom_select(
            ctrl,
            items,
            current_int.or(*selected),
            open_id == Some(ctrl_id),
            max_menu_w,
            cx,
        )),
        CustomControlKind::Edit { text } => {
            let box_el = if ctrl.enabled
                && let Some(input) = edit_input
            {
                field(input, window, cx).w(theme::scaled_px(180.))
            } else {
                let shown = edit_input
                    .map_or_else(|| text.clone(), |input| input.read(cx).committed_text());
                field_frame(false).w(theme::scaled_px(180.)).child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(theme::fs_13())
                        .text_color(theme::text_muted())
                        .child(shown),
                )
            };
            Some(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(theme::s_6())
                    .when(!ctrl.label.is_empty(), |d| {
                        d.child(
                            div()
                                .flex_none()
                                .text_size(theme::fs_12())
                                .text_color(theme::text_muted())
                                .child(ctrl.label.clone()),
                        )
                    })
                    .child(box_el)
                    .into_any_element(),
            )
        }
        CustomControlKind::Text => (!ctrl.label.is_empty()).then(|| {
            div()
                .flex_none()
                .text_size(theme::fs_12())
                .text_color(theme::text_muted())
                .child(ctrl.label.clone())
                .into_any_element()
        }),
        CustomControlKind::OpenDropDown { .. } => None,
    }
}

fn render_custom_select(
    ctrl: &CustomControl,
    items: &[CustomOption],
    selected: Option<u32>,
    is_open: bool,
    max_menu_w: Pixels,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let ctrl_id = ctrl.id;
    let id_usize = ctrl_id as usize;
    let active = selected.or_else(|| items.first().map(|o| o.id));
    let active_label = active
        .and_then(|id| items.iter().find(|o| o.id == id))
        .map_or_else(String::new, |o| o.label.clone());
    let trigger_text: SharedString = if ctrl.label.is_empty() {
        active_label.into()
    } else {
        format!("{} {active_label}", ctrl.label).into()
    };
    let trigger = Button::new(("picker-custom-sel", id_usize), trigger_text.clone())
        .variant(ButtonVariant::Standard)
        .size(ButtonSize::Small)
        .disabled(!ctrl.enabled)
        .key_stop()
        .max_w(theme::scaled_px(240.))
        .tooltip(tooltip(trigger_text))
        .on_click(cx.listener(move |ws, _: &ClickEvent, _, cx| {
            if let Some(s) = ws.picker() {
                let next = if s.custom_open.get() == Some(ctrl_id) {
                    None
                } else {
                    Some(ctrl_id)
                };
                s.close_popups();
                s.custom_open.set(next);
                if next.is_some() {
                    s.send_live(ClientMsg::ControlActivating { id: ctrl_id });
                }
                cx.notify();
            }
        }));
    let menu = is_open.then(|| {
        render_custom_option_menu(
            ("picker-custom-menu", id_usize).into(),
            "picker-custom-opt",
            ctrl_id,
            ctrl.label.clone().into(),
            items,
            active,
            theme::h_ctl_sm() + theme::s_4(),
            gpui::Anchor::BottomLeft,
            max_menu_w,
            cx,
        )
    });
    div()
        .relative()
        .flex_none()
        .child(trigger)
        .children(menu)
        .into_any_element()
}

/// Renders the overwrite confirmation dialog over the picker window when saving over an existing
/// file.
pub(crate) fn render_overwrite_dialog(
    ws: &Workspace,
    window: &Window,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    let session = ws.picker()?;
    let target = session.overwrite_target.borrow().clone()?;
    let file_name = target.file_name().map_or_else(
        || target.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let title: SharedString = t!("picker.overwrite_title").into_owned().into();
    let msg: SharedString = t!("picker.overwrite_message", name = file_name)
        .into_owned()
        .into();
    let cancel_btn = Button::new("picker-overwrite-cancel", t!("picker.cancel").into_owned())
        .on_click(cx.listener(|ws, _: &ClickEvent, window, cx| {
            dismiss_overwrite(ws, window, cx);
        }));
    let replace_btn = Button::new(
        "picker-overwrite-confirm",
        t!("picker.replace").into_owned(),
    )
    .on_click(cx.listener(move |ws, _: &ClickEvent, window, cx| {
        let path = target.clone();
        if let Some(s) = ws.picker() {
            s.overwrite_target.borrow_mut().take();
        }
        finish(ws, vec![path], false, window, cx);
    }));
    let dialog = Dialog::new("picker-overwrite", title)
        .alert(true)
        .message(msg)
        .focus_scope(&session.overwrite_focus)
        .viewport(window.viewport_size())
        .on_dismiss(cx.listener(|ws, _: &MouseDownEvent, window, cx| {
            dismiss_overwrite(ws, window, cx);
        }))
        .buttons(DialogButtons::new(cancel_btn, replace_btn).danger(true));
    Some(dialog.into_any_element())
}

pub(crate) fn dismiss_overwrite(
    ws: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if let Some(session) = ws.picker() {
        session.overwrite_target.borrow_mut().take();
        let focus = session.name_input.focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }
}

/// Whether a `SetFileTypes` entry is a visual separator (blank or rule-only label/spec, such as
/// CorelDRAW's divider between recent formats and the full alphabetical format list).
fn is_filter_separator(name: &str, spec: &str) -> bool {
    let label = format_filter_label(name, spec);
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return true;
    }
    let is_rule = |s: &str| {
        s.chars()
            .all(|c| c.is_whitespace() || matches!(c, '-' | '_' | '─' | '—' | '–'))
    };
    is_rule(trimmed) && (spec.trim().is_empty() || is_rule(spec.trim()))
}

/// Formats a filter label cleanly without duplicating the pattern if `name` already includes it
/// (e.g. `"PNG images (*.png)"`).
fn format_filter_label(name: &str, spec: &str) -> String {
    let name = name.trim();
    let spec = spec.trim();
    if name.is_empty() {
        return spec.to_owned();
    }
    if spec.is_empty() || name.contains(spec) || name.contains("(*.") {
        name.to_owned()
    } else {
        format!("{name} ({spec})")
    }
}

/// Formats a filter for hover tooltips, inserting spaces after `;` separators so long extension
/// lists (like Chrome's 30+ extension `Custom Files`) wrap cleanly inside the tooltip card.
fn format_filter_tooltip(name: &str, spec: &str) -> String {
    let name = name.trim();
    let spec = spec.trim();
    let spaced = |text: &str| {
        text.split(';')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("; ")
    };
    if name.is_empty() {
        return spaced(spec);
    }
    if spec.is_empty() || name.contains(spec) || name.contains("(*.") {
        return spaced(name);
    }
    let clean_spec = spaced(spec);
    if spec.matches(';').count() >= 3 {
        format!("{name}\n{clean_spec}")
    } else {
        format!("{name} ({clean_spec})")
    }
}

/// Saves the picker window size into `Settings::picker_size` (separate from Explorer's window).
pub(crate) fn remember_picker_size(window: &Window, cx: &mut App) {
    let size = match window.window_bounds() {
        WindowBounds::Windowed(b) | WindowBounds::Maximized(b) | WindowBounds::Fullscreen(b) => {
            b.size
        }
    };
    let w = f32::from(size.width).round().clamp(640., 8000.) as u16;
    let h = f32::from(size.height).round().clamp(400., 8000.) as u16;
    SettingsStore::global(cx).update(cx, |store, cx| {
        store.update(|st| st.picker_size = Some([w, h]), cx);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_folders_respect_pin_last_and_app_choice() {
        let default_req = Request {
            folder: Some(r"C:\Default".into()),
            folder_from_app: Some(false),
            ..Default::default()
        };
        assert_eq!(
            start_folders(
                Some(r"C:\Pin".into()),
                Some(r"C:\Last".into()),
                &default_req
            ),
            vec![r"C:\Pin", r"C:\Last", r"C:\Default"]
        );

        let explicit_req = Request {
            folder: Some(r"C:\AppChoice".into()),
            folder_from_app: Some(true),
            ..Default::default()
        };
        assert_eq!(
            start_folders(None, Some(r"C:\Last".into()), &explicit_req),
            vec![r"C:\AppChoice"]
        );
    }

    #[test]
    fn save_extension_and_filter_switch() {
        assert_eq!(save_ext("*.jpg;*.jpeg", "png").as_deref(), Some("jpg"));
        assert_eq!(save_ext("*.*", "txt").as_deref(), Some("txt"));
        assert_eq!(save_ext("*.*", ""), None);
        assert_eq!(
            renamed_for_type("photo.png", "*.png", "*.jpg;*.jpeg").as_deref(),
            Some("photo.jpg")
        );
        assert_eq!(renamed_for_type("photo.txt", "*.png", "*.jpg"), None);
        assert_eq!(renamed_for_type("photo.png", "*.png", "*.*"), None);
    }

    #[test]
    fn apply_save_extension_preserves_hidden_extensions_and_dotted_stems() {
        let dir = Path::new("Docs");
        // Untouched initial name with hidden extension keeps its original extension.
        assert_eq!(
            apply_save_extension(dir.join("photo"), "*.*", "", "photo.jpeg", true),
            dir.join("photo.jpeg")
        );
        // Dotted numeric version stem appends rather than replacing `.12`.
        assert_eq!(
            apply_save_extension(dir.join("report 2026.12"), "*.pdf", "", "", false),
            dir.join("report 2026.12.pdf")
        );
        // Existing matching extension is never doubled.
        assert_eq!(
            apply_save_extension(dir.join("layout.PSD"), "*.psd", "psd", "", false),
            dir.join("layout.PSD")
        );
        // User-typed explicit extension is preserved.
        assert_eq!(
            apply_save_extension(dir.join("notes.md"), "*.txt", "txt", "", false),
            dir.join("notes.md")
        );
    }

    #[test]
    fn save_target_validation_rejects_illegal_names() {
        let docs = Path::new("Docs");
        assert!(valid_save_target(&docs.join("report.pdf")));
        assert!(!valid_save_target(&docs.join("foo:bar.pdf")));
        assert!(!valid_save_target(&docs.join("bad?.txt")));
        assert!(!valid_save_target(&docs.join("trailing.")));
        assert!(!valid_save_target(&docs.join("trailing ")));
    }

    #[test]
    fn quoted_and_single_names_parse() {
        assert_eq!(parse_names("a.txt"), vec!["a.txt"]);
        assert_eq!(
            parse_names(r#""a b.txt" "c.pdf""#),
            vec!["a b.txt", "c.pdf"]
        );
        assert!(parse_names("   ").is_empty());
    }

    #[test]
    fn resolve_accept_handles_remote_overwrite_and_missing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let existing = tmp.path().join("exists.psd");
        let sub = tmp.path().join("sub");
        std::fs::write(&existing, b"data").unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        let no_link = |_: &Path| None;

        // Remote folder with relative filename -> rejected cleanly without hitting Win32.
        let remote_save = AcceptQuery {
            mode: Mode::Save,
            multi: false,
            takes_folders: false,
            file_must_exist: false,
            overwrite_prompt: true,
            spec: "*.psd".into(),
            default_ext: "psd".into(),
            initial_name: String::new(),
            untouched: false,
            dir: Some(PathBuf::from("sftp://user@host/home")),
            trimmed: "out.psd".into(),
            sel: Vec::new(),
        };
        assert_eq!(
            resolve_accept_query(&remote_save, &no_link),
            AcceptOutcome::Error(AcceptError::ChooseFolderFirst)
        );

        // Save over existing file triggers overwrite confirmation.
        let save_over = AcceptQuery {
            dir: Some(tmp.path().to_path_buf()),
            trimmed: "exists".into(),
            ..remote_save
        };
        assert_eq!(
            resolve_accept_query(&save_over, &no_link),
            AcceptOutcome::AskOverwrite(existing.clone())
        );

        // Typing a subfolder navigates into it rather than saving a file with that name.
        let save_dir = AcceptQuery {
            trimmed: "sub".into(),
            ..save_over
        };
        assert_eq!(
            resolve_accept_query(&save_dir, &no_link),
            AcceptOutcome::Navigate(sub)
        );

        // Open non-existent file with file_must_exist -> FileNotFound.
        let open_missing = AcceptQuery {
            mode: Mode::Open,
            multi: false,
            takes_folders: false,
            file_must_exist: true,
            overwrite_prompt: false,
            spec: "*.*".into(),
            default_ext: String::new(),
            initial_name: String::new(),
            untouched: false,
            dir: Some(tmp.path().to_path_buf()),
            trimmed: "nope.txt".into(),
            sel: Vec::new(),
        };
        assert_eq!(
            resolve_accept_query(&open_missing, &no_link),
            AcceptOutcome::Error(AcceptError::FileNotFound)
        );

        // Open existing file succeeds.
        let open_ok = AcceptQuery {
            trimmed: "exists.psd".into(),
            ..open_missing
        };
        assert_eq!(
            resolve_accept_query(&open_ok, &no_link),
            AcceptOutcome::Finish {
                paths: vec![existing],
                is_folder: false,
            }
        );
    }

    #[test]
    fn filter_separator_detects_blank_and_rule_entries() {
        assert!(is_filter_separator("", ""));
        assert!(is_filter_separator("   ", " "));
        assert!(is_filter_separator("----------", ""));
        assert!(!is_filter_separator("All Files", "*.*"));
        assert!(!is_filter_separator("", "*.png"));
    }

    #[test]
    fn filter_tooltip_inserts_wrap_breaks_for_long_specs() {
        assert_eq!(format_filter_tooltip("All Files", "*.*"), "All Files (*.*)");
        assert_eq!(
            format_filter_tooltip("PNG images (*.png)", "*.png"),
            "PNG images (*.png)"
        );
        assert_eq!(
            format_filter_tooltip("Custom Files", "*.tif;*.jfif;*.pjp;*.apng;*.webp"),
            "Custom Files\n*.tif; *.jfif; *.pjp; *.apng; *.webp"
        );
        assert_eq!(
            format_filter_tooltip(
                "Custom Files (*.tif;*.jfif;*.pjp;*.apng)",
                "*.tif;*.jfif;*.pjp;*.apng"
            ),
            "Custom Files (*.tif; *.jfif; *.pjp; *.apng)"
        );
    }

    #[test]
    fn picker_size_clamps_to_screen() {
        let laptop = size(px(1280.), px(720.));
        let first = picker_size_for(None, laptop);
        assert!(first.width <= px(896.) && first.height <= px(504.));
        assert_eq!(
            picker_size_for(Some([900, 560]), laptop),
            size(px(900.), px(560.))
        );
    }
}
