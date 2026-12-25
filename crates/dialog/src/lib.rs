// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Arke as Windows' Open / Save dialog: a lightweight COM proxy DLL registered per user (`HKCU`)
//! for `CLSID_FileOpenDialog` and `CLSID_FileSaveDialog`.
//!
//! Each COM dialog object wraps Windows' genuine `comdlg32.dll` dialog directly (bypassing the
//! registry via `comdlg32.dll!DllGetClassObject`), mirrors every configuration call onto both
//! local state and the real dialog, and delegates `Show` over a local named pipe to `arke.exe
//! --pick <pipe>`. Whenever an app adds custom controls (`IFileDialogCustomize`), is excluded, or
//! Arke cannot answer, Windows' real dialog is shown seamlessly with every setting intact.

#![cfg_attr(
    test,
    expect(clippy::unwrap_used, reason = "a failing test should stop right there")
)]
#![cfg_attr(
    all(test, windows),
    expect(clippy::expect_used, reason = "a failing test should stop right there")
)]

/// Wire protocol types and pure helpers shared with `arke-app`.
pub mod proto;

#[cfg(windows)]
#[cfg_attr(
    test,
    expect(dead_code, reason = "tests supply canned picker responses")
)]
mod ipc;

/// Appends one diagnostic line to `%LOCALAPPDATA%\Arke\dialog.log` (capped at 256 KiB).
#[cfg_attr(
    not(windows),
    expect(dead_code, reason = "used by the Windows COM proxy")
)]
pub(crate) fn log(line: &str) {
    use std::io::Write;
    let Some(base) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let dir = std::path::PathBuf::from(base).join("Foldy");
    let path = dir.join("dialog.log");
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > 256 << 10) {
        let _ = std::fs::remove_file(&path);
    }
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let app = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let entry = format!(
            "{secs} {app}[{}] dll {}-{} {line}\n",
            std::process::id(),
            env!("CARGO_PKG_VERSION"),
            env!("ARKE_DIALOG_COMMIT"),
        );
        let _ = file.write_all(entry.as_bytes());
    }
}

/// Whether `ARKE_WINDOWS_DIALOG` enables native Windows dialogs for this process and its children.
#[cfg_attr(
    all(not(windows), not(test)),
    expect(dead_code, reason = "used by the Windows COM proxy and tests")
)]
pub(crate) fn env_bypass_enabled(val: Option<&str>) -> bool {
    val.map(str::trim).is_some_and(|v| {
        v.eq_ignore_ascii_case("1")
            || v.eq_ignore_ascii_case("true")
            || v.eq_ignore_ascii_case("yes")
            || v.eq_ignore_ascii_case("on")
    })
}

#[cfg(windows)]
pub use com::{DllCanUnloadNow, DllGetClassObject};

#[cfg(windows)]
#[expect(
    clippy::inline_always,
    clippy::ref_as_ptr,
    reason = "#[implement] generates inline(always) and reference-to-pointer casts"
)]
mod com {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    use parking_lot::Mutex;
    use windows::Win32::Foundation::{
        CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_NOINTERFACE, E_NOTIMPL,
        E_POINTER, E_UNEXPECTED, ERROR_CANCELLED, HWND, S_FALSE, S_OK,
    };
    use windows::Win32::System::Com::{
        BIND_OPTS, CoTaskMemAlloc, CoTaskMemFree, CreateBindCtx, IClassFactory, IClassFactory_Impl,
        STGM_CREATE,
    };
    use windows::Win32::System::LibraryLoader::{
        GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows::Win32::System::Ole::{
        IObjectWithSite, IObjectWithSite_Impl, IObjectWithSite_Vtbl, IOleWindow, IOleWindow_Impl,
        IOleWindow_Vtbl,
    };
    use windows::Win32::System::SystemServices::SFGAO_FILESYSTEM;
    use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    use windows::Win32::UI::Shell::Common::{COMDLG_FILTERSPEC, ITEMIDLIST};
    use windows::Win32::UI::Shell::PropertiesSystem::{
        IPropertyDescriptionList, IPropertyStore, PSCreateMemoryPropertyStore,
    };
    use windows::Win32::UI::Shell::{
        CDCONTROLSTATEF, CDCS_ENABLED, CDCS_VISIBLE, FDAP, FDE_OVERWRITE_RESPONSE,
        FDE_SHAREVIOLATION_RESPONSE, FILEOPENDIALOGOPTIONS, FOS_ALLOWMULTISELECT,
        FOS_FILEMUSTEXIST, FOS_FORCESHOWHIDDEN, FOS_OVERWRITEPROMPT, FOS_PICKFOLDERS,
        FileOpenDialog, FileSaveDialog, IFileDialog, IFileDialog_Impl, IFileDialog2,
        IFileDialog2_Impl, IFileDialog2_Vtbl, IFileDialogControlEvents,
        IFileDialogControlEvents_Impl, IFileDialogCustomize, IFileDialogCustomize_Impl,
        IFileDialogCustomize_Vtbl, IFileDialogEvents, IFileDialogEvents_Impl, IFileOpenDialog,
        IFileOpenDialog_Impl, IFileOpenDialog_Vtbl, IFileOperationProgressSink, IFileSaveDialog,
        IFileSaveDialog_Impl, IFileSaveDialog_Vtbl, IModalWindow_Impl, IShellItem, IShellItemArray,
        IShellItemFilter, SHCreateItemFromIDList, SHCreateItemFromParsingName,
        SHCreateShellItemArrayFromIDLists, SHGetIDListFromObject, SHSimpleIDListFromPath,
        SIGDN_FILESYSPATH,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow,
    };
    use windows::core::{
        GUID, HRESULT, HSTRING, IInspectable, IUnknown, Interface, PCWSTR, PWSTR, Ref, Result,
        implement, s, w,
    };
    use windows_core::{BOOL as WBOOL, IInspectable_Vtbl, IUnknownImpl as _};

    use crate::proto::{
        ClientMsg, CustomControl, CustomControlKind, CustomOption, CustomValue, DialogSync, Filter,
        Mode, PROTOCOL_VERSION, Request,
    };

    /// Delay before re-offering a pick after `OnFileOk` returned `S_FALSE` (browsers' dialog
    /// input-protection delay is 500 ms by default).
    const SECOND_OFFER_MS: u64 = 700;

    type DllGetClassObjectFn =
        unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;

    /// Loads Windows' own `comdlg32.dll!DllGetClassObject` directly so we never recurse into our
    /// own `HKCU` registration.
    fn comdlg32_class_object() -> Result<DllGetClassObjectFn> {
        // SAFETY: loads `comdlg32.dll` exclusively from System32; handle lives for the process.
        let lib =
            unsafe { LoadLibraryExW(w!("comdlg32.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }?;
        // SAFETY: `lib` is a valid loaded module handle and `"DllGetClassObject"` is NUL-terminated.
        let proc = unsafe { GetProcAddress(lib, s!("DllGetClassObject")) }
            .ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        // SAFETY: `DllGetClassObject` has the exact standard COM signature `DllGetClassObjectFn`.
        Ok(unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, DllGetClassObjectFn>(proc)
        })
    }

    /// Instantiates Windows' real `FileOpenDialog` or `FileSaveDialog` directly from `comdlg32.dll`.
    fn real_dialog(clsid: &GUID) -> Result<IFileDialog> {
        let get_class_object = comdlg32_class_object()?;
        let mut factory_ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: `clsid`, `IClassFactory::IID`, and `factory_ptr` are valid pointers.
        unsafe { get_class_object(clsid, &IClassFactory::IID, &raw mut factory_ptr) }.ok()?;
        // SAFETY: `DllGetClassObject` returned `S_OK` and initialized `factory_ptr` with a ref.
        let factory = unsafe { IClassFactory::from_raw(factory_ptr) };
        // SAFETY: `factory` is a valid COM class factory for `IFileDialog`.
        unsafe { factory.CreateInstance::<Option<&IUnknown>, IFileDialog>(None) }
    }

    fn wstr(p: &PCWSTR) -> String {
        if p.is_null() {
            String::new()
        } else {
            // SAFETY: caller supplied a NUL-terminated UTF-16 string pointer.
            unsafe { p.to_string() }.unwrap_or_default()
        }
    }

    fn co_string(text: &str) -> Result<PWSTR> {
        let h = HSTRING::from(text);
        let wide: &[u16] = &h;
        let count = wide.len() + 1;
        // SAFETY: allocates a COM task memory buffer large enough for `wide` plus trailing NUL.
        let ptr = unsafe { CoTaskMemAlloc(count * size_of::<u16>()) }.cast::<u16>();
        if ptr.is_null() {
            return Err(E_FAIL.into());
        }
        // SAFETY: `ptr` has space for `wide.len() + 1` elements and does not overlap `wide`.
        unsafe { std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len()) };
        // SAFETY: `ptr` has space for `wide.len() + 1` elements; advances to the NUL slot.
        let tail = unsafe { ptr.add(wide.len()) };
        // SAFETY: writes the trailing NUL terminator within the allocated buffer.
        unsafe { *tail = 0 };
        Ok(PWSTR(ptr))
    }

    fn item_path(item: &IShellItem) -> Option<String> {
        // SAFETY: `item` is a valid `IShellItem` COM pointer.
        let raw = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }.ok()?;
        // SAFETY: `raw` is a valid NUL-terminated UTF-16 string returned by `GetDisplayName`.
        let text = unsafe { raw.to_string() }.ok();
        // SAFETY: `raw` was allocated with `CoTaskMemAlloc` by `GetDisplayName` and is freed once.
        unsafe { CoTaskMemFree(Some(raw.0.cast::<c_void>())) };
        text
    }

    /// Creates a real filesystem `IShellItem` for `path`, including non-existent Save targets
    /// (parsed with `STGM_CREATE` bind context so `SFGAO_FILESYSTEM` is set, matching Windows'
    /// Save dialog and print drivers such as Microsoft Print to PDF).
    fn item_for(path: &str) -> Result<IShellItem> {
        let wide = HSTRING::from(path);
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 string.
        if let Ok(item) = unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(&wide, None) } {
            return Ok(item);
        }
        // SAFETY: `CreateBindCtx(0)` allocates a standard COM bind context.
        if let Ok(bc) = unsafe { CreateBindCtx(0) } {
            let opts = BIND_OPTS {
                cbStruct: u32::try_from(size_of::<BIND_OPTS>()).unwrap_or(0),
                grfFlags: 0,
                grfMode: STGM_CREATE.0,
                dwTickCountDeadline: 0,
            };
            // SAFETY: `opts` is a valid `BIND_OPTS` struct.
            if unsafe { bc.SetBindOptions(&raw const opts) }.is_ok() {
                // SAFETY: `wide` and `bc` are valid COM parameters.
                let created =
                    unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(&wide, &bc) };
                if let Ok(item) = created {
                    return Ok(item);
                }
            }
        }
        // SAFETY: fallback bare PIDL when parsing fails.
        let pidl = unsafe { SHSimpleIDListFromPath(&wide) };
        if pidl.is_null() {
            return Err(E_FAIL.into());
        }
        // SAFETY: `pidl` is a non-null ITEMIDLIST returned by `SHSimpleIDListFromPath`.
        let item = unsafe { SHCreateItemFromIDList::<IShellItem>(pidl) };
        // SAFETY: `pidl` was allocated by the shell task allocator and is freed once.
        unsafe { CoTaskMemFree(Some(pidl.cast::<c_void>())) };
        item
    }

    /// Creates an `IShellItemArray` of real filesystem items (preserving `SFGAO_FILESYSTEM` for
    /// Qt 6 and print drivers).
    fn items_for(paths: &[String]) -> Result<IShellItemArray> {
        let mut pidls: Vec<*mut ITEMIDLIST> = Vec::with_capacity(paths.len());
        for path in paths {
            let pidl = item_for(path)
                .ok()
                .and_then(|item| {
                    // SAFETY: `item` is a valid `IShellItem`.
                    unsafe { SHGetIDListFromObject(&item) }.ok()
                })
                .unwrap_or_else(|| {
                    let wide = HSTRING::from(path.as_str());
                    // SAFETY: `wide` is a valid NUL-terminated UTF-16 string.
                    unsafe { SHSimpleIDListFromPath(&wide) }
                });
            if !pidl.is_null() {
                pidls.push(pidl);
            }
        }
        let consts: Vec<*const ITEMIDLIST> = pidls.iter().map(|&p| p.cast_const()).collect();
        // SAFETY: every pointer in `consts` is a valid ITEMIDLIST for the duration of this call.
        let array = unsafe { SHCreateShellItemArrayFromIDLists(&consts) };
        for pidl in pidls {
            // SAFETY: each PIDL was allocated by the COM task allocator and is freed once.
            unsafe { CoTaskMemFree(Some(pidl.cast::<c_void>())) };
        }
        array
    }

    /// `ARKE_DIALOG_TRACE=1`: records every COM call in `dialog.log` for diagnosing apps.
    fn trace(call: &str) {
        static ON: OnceLock<bool> = OnceLock::new();
        if *ON.get_or_init(|| std::env::var_os("ARKE_DIALOG_TRACE").is_some()) {
            crate::log(&format!("call {call}"));
        }
    }

    fn exe_name() -> String {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default()
    }

    fn clean_label(text: &str) -> String {
        text.replace('&', "").trim().to_owned()
    }

    #[derive(Clone)]
    struct GroupState {
        label: String,
        visible: bool,
        enabled: bool,
    }

    #[derive(Clone)]
    struct TrackedOption {
        id: u32,
        label: String,
        visible: bool,
    }

    #[derive(Clone)]
    enum TrackedKind {
        Select {
            items: Vec<TrackedOption>,
            selected: Option<u32>,
        },
        Check {
            checked: bool,
        },
        Edit {
            text: String,
        },
        OpenDropDown {
            items: Vec<TrackedOption>,
            selected: Option<u32>,
        },
        Text,
    }

    #[derive(Clone)]
    struct TrackedControl {
        id: u32,
        group_id: Option<u32>,
        label: String,
        visible: bool,
        enabled: bool,
        kind: TrackedKind,
    }

    enum ControlChange {
        ItemSelected(u32, u32),
        CheckToggled(u32, bool),
    }

    #[derive(Default)]
    struct State {
        options: FILEOPENDIALOGOPTIONS,
        title: String,
        ok_label: String,
        filters: Vec<Filter>,
        type_index: u32,
        default_ext: String,
        folder: Option<String>,
        default_folder: Option<String>,
        file_name: String,
        /// Visual groups (`StartVisualGroup`) tracking label, visibility, and enabled state.
        groups: HashMap<u32, GroupState>,
        /// Currently open visual group id between `StartVisualGroup` and `EndVisualGroup`.
        active_group: Option<u32>,
        /// Controls added via `IFileDialogCustomize`, forwarded to Arke's picker bar.
        controls: Vec<TrackedControl>,
        sinks: Vec<(u32, IFileDialogEvents)>,
        /// Saved property store handed in by `SetProperties`.
        properties: Option<IPropertyStore>,
        /// Paths returned by Arke (`None` when Windows' real dialog was shown).
        result: Option<Vec<String>>,
        /// Temporary selection path used while probing `OnSelectionChange` for `folder_label`.
        probe: Option<String>,
        /// Owner `HWND` while `Show` is running, answered by `IOleWindow::GetWindow` for WPF.
        showing_owner: Option<isize>,
    }

    // `Agile = false`: Windows' own dialog rejects `IAgileObject` and `IMarshal`.
    #[implement(
        IFileOpenDialog,
        IFileSaveDialog,
        IFileDialog2,
        IFileDialogCustomize,
        IOleWindow,
        IObjectWithSite,
        Agile = false
    )]
    pub(super) struct Dialog {
        save: bool,
        real: IFileDialog,
        st: RefCell<State>,
    }

    impl Dialog {
        fn new(save: bool) -> Result<Self> {
            let real = real_dialog(if save {
                &FileSaveDialog
            } else {
                &FileOpenDialog
            })?;
            // SAFETY: `real` is a freshly created valid `IFileDialog`.
            let options = unsafe { real.GetOptions() }.unwrap_or_default();
            Ok(Self {
                save,
                real,
                st: RefCell::new(State {
                    type_index: 1,
                    options,
                    ..Default::default()
                }),
            })
        }

        fn picked(&self) -> Option<Vec<String>> {
            self.st.borrow().result.clone()
        }

        fn first_picked(&self) -> Option<String> {
            self.st
                .borrow()
                .result
                .as_ref()
                .and_then(|items| items.first().cloned())
        }

        /// Snapshots all currently visible `IFileDialogCustomize` controls for the picker UI.
        /// Clones tracked state and releases `self.st` BEFORE calling into `self.real` so any
        /// re-entrant COM callback cannot trigger a `RefCell` borrow panic.
        fn snapshot_controls(&self) -> Vec<CustomControl> {
            let real_custom = self.real.cast::<IFileDialogCustomize>().ok();
            let (controls, groups) = {
                let st = self.st.borrow();
                (st.controls.clone(), st.groups.clone())
            };
            let select_snapshot = |ctrl_id: u32,
                                   items: &[TrackedOption],
                                   selected: Option<u32>|
             -> Option<(Vec<CustomOption>, Option<u32>)> {
                let visible_items: Vec<CustomOption> = items
                    .iter()
                    .filter(|opt| opt.visible)
                    .map(|opt| CustomOption {
                        id: opt.id,
                        label: opt.label.clone(),
                    })
                    .collect();
                if visible_items.is_empty() {
                    return None;
                }
                let chosen = selected
                    .or_else(|| {
                        real_custom.as_ref().and_then(|c| {
                            // SAFETY: queries the real dialog's current combo/radio/dropdown selection.
                            unsafe { c.GetSelectedControlItem(ctrl_id) }.ok()
                        })
                    })
                    .filter(|id| visible_items.iter().any(|opt| opt.id == *id))
                    .or_else(|| visible_items.first().map(|item| item.id));
                Some((visible_items, chosen))
            };
            controls
                .iter()
                .filter_map(|ctrl| {
                    let (g_vis, g_en, g_label) = ctrl
                        .group_id
                        .and_then(|gid| groups.get(&gid))
                        .map_or((true, true, ""), |g| {
                            (g.visible, g.enabled, g.label.as_str())
                        });
                    if !(ctrl.visible && g_vis) {
                        return None;
                    }
                    let enabled = ctrl.enabled && g_en;
                    let label = if ctrl.label.is_empty() {
                        g_label.to_owned()
                    } else {
                        ctrl.label.clone()
                    };
                    let kind = match &ctrl.kind {
                        TrackedKind::Select { items, selected } => {
                            let (items, selected) = select_snapshot(ctrl.id, items, *selected)?;
                            CustomControlKind::Select { items, selected }
                        }
                        TrackedKind::OpenDropDown { items, selected } => {
                            let (items, selected) = select_snapshot(ctrl.id, items, *selected)?;
                            CustomControlKind::OpenDropDown { items, selected }
                        }
                        TrackedKind::Check { checked } => {
                            if label.is_empty() {
                                return None;
                            }
                            CustomControlKind::Check { checked: *checked }
                        }
                        TrackedKind::Edit { text } => {
                            CustomControlKind::Edit { text: text.clone() }
                        }
                        TrackedKind::Text => {
                            if label.is_empty() {
                                return None;
                            }
                            CustomControlKind::Text
                        }
                    };
                    Some(CustomControl {
                        id: ctrl.id,
                        label,
                        enabled,
                        kind,
                    })
                })
                .collect()
        }

        fn request(&self, owner: HWND) -> Request {
            let controls = self.snapshot_controls();
            let mut req = {
                let st = self.st.borrow();
                let mode = if st.options.0 & FOS_PICKFOLDERS.0 != 0 {
                    Mode::Folder
                } else if self.save {
                    Mode::Save
                } else {
                    Mode::Open
                };
                let (file_dir, clean_file_name) = {
                    let p = Path::new(&st.file_name);
                    if p.is_absolute() {
                        (
                            p.parent().map(|d| d.to_string_lossy().into_owned()),
                            p.file_name().map_or_else(
                                || st.file_name.clone(),
                                |n| n.to_string_lossy().into_owned(),
                            ),
                        )
                    } else {
                        (None, st.file_name.clone())
                    }
                };
                let folder_from_app = st.folder.is_some() || file_dir.is_some();
                let folder = st
                    .folder
                    .clone()
                    .or_else(|| st.default_folder.clone())
                    .or(file_dir);
                Request {
                    protocol_version: PROTOCOL_VERSION,
                    mode,
                    multi: st.options.0 & FOS_ALLOWMULTISELECT.0 != 0,
                    title: st.title.clone(),
                    ok_label: st.ok_label.clone(),
                    folder,
                    file_name: clean_file_name,
                    filters: st.filters.clone(),
                    filter_index: st.type_index.max(1),
                    default_ext: st.default_ext.trim_start_matches('.').to_owned(),
                    overwrite_prompt: self.save && (st.options.0 & FOS_OVERWRITEPROMPT.0 != 0),
                    file_must_exist: !self.save && (st.options.0 & FOS_FILEMUSTEXIST.0 != 0),
                    show_hidden: st.options.0 & FOS_FORCESHOWHIDDEN.0 != 0,
                    owner: owner.0 as isize,
                    app: exe_name(),
                    folder_label: String::new(),
                    folder_from_app: Some(folder_from_app),
                    controls,
                }
            };
            // Query `self.real.GetFolder()` only after `self.st` borrow is dropped.
            if req.folder.is_none() {
                // SAFETY: `self.real` is a valid `IFileDialog`.
                req.folder = unsafe { self.real.GetFolder() }
                    .ok()
                    .and_then(|item| item_path(&item));
            }
            req
        }

        /// Writes user-chosen custom control values back into `self.real` and notifies any
        /// `IFileDialogControlEvents` sinks.
        fn apply_control_values(
            &self,
            me: &IFileDialog,
            values: &[(u32, CustomValue)],
            sinks: &[IFileDialogEvents],
        ) {
            if values.is_empty() {
                return;
            }
            let Ok(real_custom) = self.real.cast::<IFileDialogCustomize>() else {
                return;
            };
            let me_custom = me.cast::<IFileDialogCustomize>().ok();
            let mut real_sets: Vec<(u32, CustomValue)> = Vec::new();
            let mut changed: Vec<ControlChange> = Vec::new();
            {
                let mut st = self.st.borrow_mut();
                for (id, value) in values {
                    let Some(ctrl) = st.controls.iter_mut().find(|c| c.id == *id) else {
                        continue;
                    };
                    match (&mut ctrl.kind, value) {
                        (
                            TrackedKind::Select { selected, .. }
                            | TrackedKind::OpenDropDown { selected, .. },
                            CustomValue::Int(item_id),
                        ) => {
                            if *selected != Some(*item_id) {
                                *selected = Some(*item_id);
                                real_sets.push((*id, CustomValue::Int(*item_id)));
                                changed.push(ControlChange::ItemSelected(*id, *item_id));
                            }
                        }
                        (TrackedKind::Check { checked }, CustomValue::Int(flag)) => {
                            let want = *flag != 0;
                            if *checked != want {
                                *checked = want;
                                real_sets.push((*id, CustomValue::Int(u32::from(want))));
                                changed.push(ControlChange::CheckToggled(*id, want));
                            }
                        }
                        (TrackedKind::Edit { text }, CustomValue::Text(new_text))
                            if text != new_text =>
                        {
                            text.clone_from(new_text);
                            real_sets.push((*id, CustomValue::Text(new_text.clone())));
                        }
                        _ => {}
                    }
                }
            }
            for (id, value) in &real_sets {
                match value {
                    CustomValue::Int(v) => {
                        let is_check =
                            self.st.borrow().controls.iter().any(|c| {
                                c.id == *id && matches!(c.kind, TrackedKind::Check { .. })
                            });
                        if is_check {
                            // SAFETY: updates the real dialog's check button state.
                            let _ = unsafe { real_custom.SetCheckButtonState(*id, *v != 0) };
                        } else {
                            // SAFETY: updates the real dialog's selected combo/radio/dropdown item.
                            let _ = unsafe { real_custom.SetSelectedControlItem(*id, *v) };
                        }
                    }
                    CustomValue::Text(text) => {
                        let wide = HSTRING::from(text.as_str());
                        // SAFETY: updates the real dialog's edit box text.
                        let _ = unsafe { real_custom.SetEditBoxText(*id, &wide) };
                    }
                }
            }
            let Some(me_custom) = me_custom else {
                return;
            };
            let me_ptr = Interface::as_raw(&me_custom);
            for sink in sinks {
                let Ok(ctrl_sink) = sink.cast::<IFileDialogControlEvents>() else {
                    continue;
                };
                for change in &changed {
                    match *change {
                        ControlChange::CheckToggled(id, want) => {
                            // SAFETY: notifies the app's `OnCheckButtonToggled` callback.
                            let _ = unsafe {
                                (Interface::vtable(&ctrl_sink).OnCheckButtonToggled)(
                                    Interface::as_raw(&ctrl_sink),
                                    me_ptr,
                                    id,
                                    WBOOL::from(want),
                                )
                            };
                        }
                        ControlChange::ItemSelected(id, item) => {
                            // SAFETY: notifies the app's `OnItemSelected` callback.
                            let _ = unsafe {
                                (Interface::vtable(&ctrl_sink).OnItemSelected)(
                                    Interface::as_raw(&ctrl_sink),
                                    me_ptr,
                                    id,
                                    item,
                                )
                            };
                        }
                    }
                }
            }
        }
    }

    impl Drop for Dialog {
        fn drop(&mut self) {
            let cookies: Vec<u32> = self.st.get_mut().sinks.drain(..).map(|(c, _)| c).collect();
            for cookie in cookies {
                // SAFETY: `self.real` is alive during drop and each cookie came from `Advise`.
                let _ = unsafe { self.real.Unadvise(cookie) };
            }
        }
    }

    /// Interface vtable lengths for [`Dialog`], used to wrap `QueryInterface` so `IInspectable`
    /// is rejected (Windows' real dialog is not WinRT `IInspectable`, and .NET CsWinRT fails to
    /// cast objects that answer `IInspectable` to `IFileOpenDialog`).
    const TABLES: [(GUID, usize); 7] = [
        (
            IUnknown::IID,
            size_of::<IInspectable_Vtbl>() / size_of::<usize>(),
        ),
        (
            IFileOpenDialog::IID,
            size_of::<IFileOpenDialog_Vtbl>() / size_of::<usize>(),
        ),
        (
            IFileSaveDialog::IID,
            size_of::<IFileSaveDialog_Vtbl>() / size_of::<usize>(),
        ),
        (
            IFileDialog2::IID,
            size_of::<IFileDialog2_Vtbl>() / size_of::<usize>(),
        ),
        (
            IFileDialogCustomize::IID,
            size_of::<IFileDialogCustomize_Vtbl>() / size_of::<usize>(),
        ),
        (
            IOleWindow::IID,
            size_of::<IOleWindow_Vtbl>() / size_of::<usize>(),
        ),
        (
            IObjectWithSite::IID,
            size_of::<IObjectWithSite_Vtbl>() / size_of::<usize>(),
        ),
    ];

    /// Cloned vtables: `(original_vtable, patched_vtable_after_header)`.
    static COPIES: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

    /// Isolates a Rust panic at a COM `HRESULT` boundary so a fault never unwinds across FFI
    /// into a host Windows application.
    fn catch_hresult(f: impl FnOnce() -> HRESULT) -> HRESULT {
        if let Ok(hr) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            hr
        } else {
            crate::log("error: caught panic at COM FFI boundary");
            E_UNEXPECTED
        }
    }

    /// Isolates a Rust panic at a `windows_core::Result` COM method boundary.
    fn catch_com<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
        if let Ok(res) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            res
        } else {
            crate::log("error: caught panic inside COM method");
            Err(E_UNEXPECTED.into())
        }
    }

    /// Patched `QueryInterface` that refuses `IInspectable` and forwards everything else to the
    /// original `#[implement]` `QueryInterface`.
    unsafe extern "system" fn query_without_inspectable(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        catch_hresult(|| {
            if !iid.is_null() {
                // SAFETY: caller guarantees `iid` points to a readable GUID.
                let requested = unsafe { *iid };
                if requested == IInspectable::IID {
                    if !out.is_null() {
                        // SAFETY: caller guarantees `out` is a writable pointer slot.
                        unsafe { *out = std::ptr::null_mut() };
                    }
                    return E_NOINTERFACE;
                }
            }
            // SAFETY: `this` is a COM object pointer whose first word is the patched vtable pointer.
            let table = unsafe { *(this.cast::<*const usize>()) };
            // SAFETY: slot `-1` of our cloned vtable holds the original vtable address.
            let header = unsafe { table.sub(1) };
            // SAFETY: `header` points to the readable original vtable slot.
            let original = unsafe { *header } as *const usize;
            // SAFETY: slot 0 of the original COM vtable is `QueryInterface`.
            let orig_qi_word = unsafe { *original };
            // SAFETY: `orig_qi_word` is the original `QueryInterface` function pointer.
            let query: unsafe extern "system" fn(
                *mut c_void,
                *const GUID,
                *mut *mut c_void,
            ) -> HRESULT = unsafe { std::mem::transmute(orig_qi_word) };
            // SAFETY: forwards the COM `QueryInterface` call unchanged.
            unsafe { query(this, iid, out) }
        })
    }

    /// Creates a COM [`Dialog`] whose vtables reject `IInspectable` just like Windows' real dialog.
    fn make(save: bool) -> Result<IUnknown> {
        let unk: IUnknown = Dialog::new(save)?.into();
        for (iid, len) in TABLES {
            let mut slot = std::ptr::null_mut();
            // SAFETY: queries `unk` for one of its own implemented interfaces.
            if unsafe { unk.query(&raw const iid, &raw mut slot) }.is_err() || slot.is_null() {
                continue;
            }
            // Release the temporary interface ref immediately (`unk` keeps the object alive).
            // SAFETY: `slot` was just populated by `unk.query`.
            let iface = unsafe { IUnknown::from_raw(slot) };
            let field = iface.as_raw().cast::<usize>();
            // SAFETY: `field` points to the vtable pointer slot of this interface subobject.
            let table = unsafe { *field };
            let copy = {
                let mut copies = COPIES.lock();
                if copies.iter().any(|&(_, copy)| copy == table) {
                    continue;
                }
                if let Some(&(_, copy)) = copies.iter().find(|&&(orig, _)| orig == table) {
                    copy
                } else {
                    let mut cloned = Vec::with_capacity(len + 1);
                    cloned.push(table);
                    cloned.push(query_without_inspectable as *const () as usize);
                    let src = table as *const usize;
                    for idx in 1..len {
                        // SAFETY: `src` is a valid vtable with `len` entries.
                        let entry = unsafe { src.add(idx) };
                        // SAFETY: `entry` points to a readable vtable function pointer.
                        cloned.push(unsafe { *entry });
                    }
                    let leaked = Box::leak(cloned.into_boxed_slice()).as_ptr();
                    // SAFETY: advances past the 1-word header (`original_vtable`) to slot 0.
                    let copy = unsafe { leaked.add(1) } as usize;
                    copies.push((table, copy));
                    copy
                }
            };
            // SAFETY: replaces the vtable slot of this freshly constructed unshared object.
            unsafe { *field = copy };
        }
        Ok(unk)
    }

    /// Existing folder and file paths for probing an app's OK button label on folder vs. file.
    fn probe_paths() -> Option<(String, String)> {
        let dir =
            PathBuf::from(std::env::var_os("SystemRoot").or_else(|| std::env::var_os("windir"))?);
        let file = ["win.ini", "notepad.exe", "explorer.exe"]
            .iter()
            .map(|name| dir.join(name))
            .find(|path| path.is_file())?;
        dir.is_dir().then(|| {
            (
                dir.to_string_lossy().into_owned(),
                file.to_string_lossy().into_owned(),
            )
        })
    }

    impl Dialog_Impl {
        /// Probes whether an Open dialog accepts folders too (by checking if the app's
        /// `OnSelectionChange` handler gives the OK button a distinct label for a folder).
        fn folder_label(&self) -> String {
            let (sinks, before, plain_open) = {
                let st = self.st.borrow();
                (
                    st.sinks.iter().map(|(_, s)| s.clone()).collect::<Vec<_>>(),
                    st.ok_label.clone(),
                    !self.save && (st.options.0 & FOS_PICKFOLDERS.0 == 0),
                )
            };
            if !plain_open || sinks.is_empty() {
                return String::new();
            }
            let Some((folder, file)) = probe_paths() else {
                return String::new();
            };
            let Ok(me) = self.to_interface::<IFileOpenDialog>().cast::<IFileDialog>() else {
                return String::new();
            };
            let ask = |path: &str| -> String {
                {
                    let mut st = self.st.borrow_mut();
                    st.probe = Some(path.to_owned());
                    st.ok_label.clear();
                }
                for sink in &sinks {
                    // SAFETY: invokes the app's registered `OnSelectionChange` COM callback.
                    let _ = unsafe {
                        (Interface::vtable(sink).OnSelectionChange)(
                            Interface::as_raw(sink),
                            Interface::as_raw(&me),
                        )
                    };
                }
                self.st.borrow().ok_label.clone()
            };
            let for_folder = ask(&folder);
            let for_file = ask(&file);
            {
                let mut st = self.st.borrow_mut();
                st.probe = None;
                st.ok_label = if for_file.trim().is_empty() {
                    before
                } else {
                    for_file.clone()
                };
            }
            crate::proto::folder_label_from(&for_folder, &for_file)
        }

        /// Fires the initial `OnTypeChange` (when file types exist) and `OnFolderChange` callbacks
        /// that Windows' dialog invokes right when opening, so apps such as CorelDRAW can hide
        /// format-irrelevant controls and populate combo boxes before Arke displays the picker.
        fn notify_initial_events(&self) {
            let (sinks, has_filters) = {
                let st = self.st.borrow();
                (
                    st.sinks.iter().map(|(_, s)| s.clone()).collect::<Vec<_>>(),
                    !st.filters.is_empty(),
                )
            };
            if sinks.is_empty() {
                return;
            }
            let Ok(me) = self.to_interface::<IFileOpenDialog>().cast::<IFileDialog>() else {
                return;
            };
            if has_filters {
                for sink in &sinks {
                    // SAFETY: invokes the app's registered initial `OnTypeChange` callback.
                    let _ = unsafe {
                        (Interface::vtable(sink).OnTypeChange)(
                            Interface::as_raw(sink),
                            Interface::as_raw(&me),
                        )
                    };
                }
            }
            for sink in &sinks {
                // SAFETY: invokes the app's registered `OnFolderChange` callback.
                let _ = unsafe {
                    (Interface::vtable(sink).OnFolderChange)(
                        Interface::as_raw(sink),
                        Interface::as_raw(&me),
                    )
                };
            }
        }

        /// Executes one live picker event (`OnTypeChange`, `OnItemSelected`, `OnCheckButtonToggled`,
        /// `OnControlActivating`) on the host app's STA thread and returns the resulting dialog
        /// snapshot so Arke's picker UI updates immediately.
        fn handle_live_event(&self, msg: ClientMsg) -> DialogSync {
            let (before_name, before_ok, mut before_type, sinks) = {
                let st = self.st.borrow();
                (
                    st.file_name.clone(),
                    st.ok_label.clone(),
                    st.type_index,
                    st.sinks.iter().map(|(_, s)| s.clone()).collect::<Vec<_>>(),
                )
            };
            let Ok(me) = self.to_interface::<IFileOpenDialog>().cast::<IFileDialog>() else {
                return DialogSync {
                    controls: self.snapshot_controls(),
                    ..Default::default()
                };
            };
            match msg {
                ClientMsg::TypeChanged { filter_index } => {
                    let ix = filter_index.max(1);
                    before_type = ix;
                    self.st.borrow_mut().type_index = ix;
                    // SAFETY: keeps Windows' real dialog aligned with the user's chosen filter.
                    let _ = unsafe { self.real.SetFileTypeIndex(ix) };
                    for sink in &sinks {
                        // SAFETY: invokes the app's `OnTypeChange` callback on its STA thread.
                        let _ = unsafe {
                            (Interface::vtable(sink).OnTypeChange)(
                                Interface::as_raw(sink),
                                Interface::as_raw(&me),
                            )
                        };
                    }
                }
                ClientMsg::ControlChanged { id, value } => {
                    self.apply_control_values(&me, &[(id, value)], &sinks);
                }
                ClientMsg::ControlActivating { id } => {
                    if let Ok(me_custom) = me.cast::<IFileDialogCustomize>() {
                        let me_ptr = Interface::as_raw(&me_custom);
                        for sink in &sinks {
                            let Ok(ctrl_sink) = sink.cast::<IFileDialogControlEvents>() else {
                                continue;
                            };
                            // SAFETY: invokes the app's `OnControlActivating` callback.
                            let _ = unsafe {
                                (Interface::vtable(&ctrl_sink).OnControlActivating)(
                                    Interface::as_raw(&ctrl_sink),
                                    me_ptr,
                                    id,
                                )
                            };
                        }
                    }
                }
                ClientMsg::Finish(_) => {}
            }
            let (after_name, after_ok, after_type) = {
                let st = self.st.borrow();
                (st.file_name.clone(), st.ok_label.clone(), st.type_index)
            };
            DialogSync {
                controls: self.snapshot_controls(),
                file_name: (after_name != before_name).then_some(after_name),
                ok_label: (after_ok != before_ok).then_some(after_ok),
                filter_index: (after_type != before_type).then_some(after_type),
            }
        }
    }

    struct ShownGuard<'a>(&'a RefCell<State>);

    impl Drop for ShownGuard<'_> {
        fn drop(&mut self) {
            if let Ok(mut st) = self.0.try_borrow_mut() {
                st.showing_owner = None;
            }
        }
    }

    impl IModalWindow_Impl for Dialog_Impl {
        fn Show(&self, owner: HWND) -> Result<()> {
            catch_com(|| self.show_inner(owner))
        }
    }

    impl Dialog_Impl {
        #[expect(
            clippy::too_many_lines,
            reason = "Show coordinates fallback, owner modality, IPC, and COM event notifications in order"
        )]
        fn show_inner(&self, owner: HWND) -> Result<()> {
            trace("Show");
            let _shown = ShownGuard(&self.st);

            let off = std::env::var_os("ARKE_DIALOG_OFF").is_some();
            if off {
                crate::log("show: Windows dialog (ARKE_DIALOG_OFF)");
                // SAFETY: delegates `Show` directly to Windows' real `IFileDialog`.
                return unsafe { self.real.Show(Some(owner)) };
            }

            let folder_label = self.folder_label();
            self.st.borrow_mut().showing_owner = Some(owner.0 as isize);

            // Notify initial `OnTypeChange` and `OnFolderChange` before building the request so
            // format-dependent controls (e.g. CorelDRAW Export) are already filtered and populated,
            // and browsers' input protectors see `OnFolderChange` before `OnFileOk`.
            self.notify_initial_events();

            let mut req = self.request(owner);
            if !folder_label.is_empty() {
                crate::log(&format!(
                    "show: app also accepts folders (button label {folder_label:?})"
                ));
            }
            req.folder_label = folder_label;
            let has_owner = !owner.is_invalid();
            {
                let mut pid = 0u32;
                // SAFETY: `pid` is a valid out pointer; `owner` may be null/invalid safely.
                unsafe { GetWindowThreadProcessId(owner, Some(&raw mut pid)) };
                // SAFETY: plain Win32 query.
                let front = unsafe { GetForegroundWindow() } == owner;
                crate::log(&format!(
                    "show: {:?}, controls={}, owner {:?} (pid {pid}), owner foreground: {front}",
                    req.mode,
                    req.controls.len(),
                    owner.0
                ));
            }

            if has_owner {
                // SAFETY: disables the owner window while our modal picker runs.
                let _ = unsafe { EnableWindow(owner, false) };
            }

            #[cfg(test)]
            let answer = {
                tests::LAST_REQUEST.with(|slot| *slot.borrow_mut() = Some(req.clone()));
                let scripted: Vec<ClientMsg> =
                    tests::LIVE_EVENTS.with(|q| std::mem::take(&mut *q.borrow_mut()));
                for ev in scripted {
                    let sync = self.handle_live_event(ev);
                    tests::SYNC_LOG.with(|log| log.borrow_mut().push(sync));
                }
                tests::CANNED.with(|c| c.borrow_mut().take())
            };
            #[cfg(not(test))]
            let answer = crate::ipc::pick(&req, owner, |msg| self.handle_live_event(msg));

            if has_owner {
                // SAFETY: re-enables the owner window once the picker finishes.
                let _ = unsafe { EnableWindow(owner, true) };
                // SAFETY: returns foreground focus to the calling app's window.
                let _ = unsafe { SetForegroundWindow(owner) };
            }

            let Some(resp) = answer else {
                crate::log(&format!(
                    "show: no answer from Arke ({:?}), falling back to Windows dialog",
                    req.mode
                ));
                // SAFETY: falls back to Windows' real `IFileDialog`.
                return unsafe { self.real.Show(Some(owner)) };
            };
            if resp.windows {
                crate::log("show: user chose Windows dialog for this app");
                // SAFETY: hands over to Windows' real `IFileDialog` as requested by the user.
                return unsafe { self.real.Show(Some(owner)) };
            }
            if !resp.ok || resp.paths.is_empty() {
                crate::log("show: cancelled");
                return Err(ERROR_CANCELLED.to_hresult().into());
            }

            let sink_count = self.st.borrow().sinks.len();
            crate::log(&format!(
                "show: {:?} picked {} item(s), {sink_count} event sink(s)",
                req.mode,
                resp.paths.len()
            ));
            {
                let mut st = self.st.borrow_mut();
                st.type_index = resp.filter_index.max(1);
                st.file_name = Path::new(&resp.paths[0])
                    .file_name()
                    .map_or_default(|n| n.to_string_lossy().into_owned());
                st.result = Some(resp.paths);
            }

            let me: IFileDialog = self.to_interface::<IFileOpenDialog>().cast()?;
            let sinks: Vec<IFileDialogEvents> = self
                .st
                .borrow()
                .sinks
                .iter()
                .map(|(_, s)| s.clone())
                .collect();
            self.apply_control_values(&me, &resp.control_values, &sinks);

            // Notify `OnFolderChanging` with the folder of the picked item (Qt 6 records
            // `currentFolder` only from `OnFolderChanging`).
            let picked_in = {
                let first = self.first_picked().unwrap_or_default();
                if req.mode == Mode::Folder {
                    Some(first)
                } else {
                    Path::new(&first)
                        .parent()
                        .map(|d| d.to_string_lossy().into_owned())
                }
            };
            if let Some(dir) = picked_in.filter(|d| !d.is_empty())
                && let Ok(item) = item_for(&dir)
            {
                for sink in &sinks {
                    // SAFETY: notifies the app's `OnFolderChanging` callback with a valid `IShellItem`.
                    let _ = unsafe {
                        (Interface::vtable(sink).OnFolderChanging)(
                            Interface::as_raw(sink),
                            Interface::as_raw(&me),
                            Interface::as_raw(&item),
                        )
                    };
                }
            }

            for sink in sinks {
                let call_ok = || {
                    // SAFETY: notifies the app's `OnFileOk` callback.
                    unsafe {
                        (Interface::vtable(&sink).OnFileOk)(
                            Interface::as_raw(&sink),
                            Interface::as_raw(&me),
                        )
                    }
                };
                let mut hr = call_ok();
                if hr == S_FALSE {
                    std::thread::sleep(std::time::Duration::from_millis(SECOND_OFFER_MS));
                    hr = call_ok();
                    crate::log(&format!(
                        "show: OnFileOk returned S_FALSE, retried after {SECOND_OFFER_MS} ms: {}",
                        if hr == S_FALSE { "refused" } else { "accepted" }
                    ));
                }
                if hr == S_FALSE {
                    crate::log("show: app refused selection in OnFileOk (S_FALSE)");
                    self.st.borrow_mut().result = None;
                    return Err(ERROR_CANCELLED.to_hresult().into());
                }
                if hr != S_OK {
                    crate::log(&format!(
                        "show: OnFileOk answered {hr:?}, treating as accepted"
                    ));
                }
            }
            Ok(())
        }
    }

    impl IOleWindow_Impl for Dialog_Impl {
        fn GetWindow(&self) -> Result<HWND> {
            trace("GetWindow");
            if let Some(hwnd) = self.st.borrow().showing_owner {
                return Ok(HWND(hwnd as *mut c_void));
            }
            let ole: IOleWindow = self.real.cast()?;
            // SAFETY: delegates `GetWindow` to Windows' real dialog.
            unsafe { ole.GetWindow() }
        }

        fn ContextSensitiveHelp(&self, enter: WBOOL) -> Result<()> {
            trace("ContextSensitiveHelp");
            let ole: IOleWindow = self.real.cast()?;
            // SAFETY: delegates `ContextSensitiveHelp` to Windows' real dialog.
            unsafe { ole.ContextSensitiveHelp(enter.as_bool()) }
        }
    }

    impl IFileDialog2_Impl for Dialog_Impl {
        fn SetCancelButtonLabel(&self, label: &PCWSTR) -> Result<()> {
            trace("SetCancelButtonLabel");
            let d2: IFileDialog2 = self.real.cast()?;
            // SAFETY: delegates `SetCancelButtonLabel` to Windows' real dialog.
            unsafe { d2.SetCancelButtonLabel(*label) }
        }

        fn SetNavigationRoot(&self, psi: Ref<IShellItem>) -> Result<()> {
            trace("SetNavigationRoot");
            let d2: IFileDialog2 = self.real.cast()?;
            let item = psi.ok()?;
            // SAFETY: delegates `SetNavigationRoot` to Windows' real dialog.
            unsafe { d2.SetNavigationRoot(item) }
        }
    }

    impl IObjectWithSite_Impl for Dialog_Impl {
        fn SetSite(&self, site: Ref<IUnknown>) -> Result<()> {
            trace("SetSite");
            let ows: IObjectWithSite = self.real.cast()?;
            // SAFETY: delegates `SetSite` to Windows' real dialog.
            unsafe { ows.SetSite(site.as_ref()) }
        }

        fn GetSite(&self, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
            trace("GetSite");
            let ows: IObjectWithSite = self.real.cast()?;
            // SAFETY: delegates `GetSite` to Windows' real dialog with caller's pointers.
            unsafe { (Interface::vtable(&ows).GetSite)(Interface::as_raw(&ows), iid, out) }.ok()
        }
    }

    impl IFileDialog_Impl for Dialog_Impl {
        fn SetFileTypes(&self, n: u32, specs: *const COMDLG_FILTERSPEC) -> Result<()> {
            trace("SetFileTypes");
            if specs.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: caller guarantees `specs` points to `n` valid `COMDLG_FILTERSPEC` items.
            let slice = unsafe { std::slice::from_raw_parts(specs, n as usize) };
            self.st.borrow_mut().filters = slice
                .iter()
                .map(|spec| Filter {
                    name: wstr(&spec.pszName),
                    spec: wstr(&spec.pszSpec),
                })
                .collect();
            // SAFETY: forwards the same valid filter slice to Windows' real dialog.
            unsafe { self.real.SetFileTypes(slice) }
        }

        fn SetFileTypeIndex(&self, index: u32) -> Result<()> {
            trace("SetFileTypeIndex");
            self.st.borrow_mut().type_index = index;
            // SAFETY: forwards to Windows' real dialog.
            unsafe { self.real.SetFileTypeIndex(index) }
        }

        fn GetFileTypeIndex(&self) -> Result<u32> {
            trace("GetFileTypeIndex");
            let st = self.st.borrow();
            if st.result.is_some() || st.showing_owner.is_some() {
                return Ok(st.type_index);
            }
            drop(st);
            // SAFETY: delegates to Windows' real dialog.
            unsafe { self.real.GetFileTypeIndex() }
        }

        fn Advise(&self, sink: Ref<IFileDialogEvents>) -> Result<u32> {
            trace("Advise");
            let app_sink = sink.ok()?;
            let me = self
                .to_interface::<IFileOpenDialog>()
                .cast::<IFileDialog>()?;
            let me_custom = self.to_interface::<IFileDialogCustomize>();
            let relay: IFileDialogEvents = Relay {
                app: app_sink.clone(),
                me: me.as_raw(),
                me_custom: me_custom.as_raw(),
            }
            .into();
            // SAFETY: registers our relay sink with Windows' real dialog.
            let cookie = unsafe { self.real.Advise(&relay) }?;
            self.st.borrow_mut().sinks.push((cookie, app_sink.clone()));
            Ok(cookie)
        }

        fn Unadvise(&self, cookie: u32) -> Result<()> {
            trace("Unadvise");
            self.st.borrow_mut().sinks.retain(|(c, _)| *c != cookie);
            // SAFETY: forwards `Unadvise` to Windows' real dialog.
            unsafe { self.real.Unadvise(cookie) }
        }

        fn SetOptions(&self, fos: FILEOPENDIALOGOPTIONS) -> Result<()> {
            trace("SetOptions");
            self.st.borrow_mut().options = fos;
            // SAFETY: forwards `SetOptions` to Windows' real dialog.
            unsafe { self.real.SetOptions(fos) }
        }

        fn GetOptions(&self) -> Result<FILEOPENDIALOGOPTIONS> {
            trace("GetOptions");
            // SAFETY: delegates `GetOptions` to Windows' real dialog.
            unsafe { self.real.GetOptions() }
        }

        fn SetDefaultFolder(&self, psi: Ref<IShellItem>) -> Result<()> {
            trace("SetDefaultFolder");
            let item = psi.ok()?;
            self.st.borrow_mut().default_folder = item_path(item);
            // SAFETY: forwards `SetDefaultFolder` to Windows' real dialog.
            unsafe { self.real.SetDefaultFolder(item) }
        }

        fn SetFolder(&self, psi: Ref<IShellItem>) -> Result<()> {
            trace("SetFolder");
            let item = psi.ok()?;
            self.st.borrow_mut().folder = item_path(item);
            // SAFETY: forwards `SetFolder` to Windows' real dialog.
            unsafe { self.real.SetFolder(item) }
        }

        fn GetFolder(&self) -> Result<IShellItem> {
            trace("GetFolder");
            if let Some(first) = self.first_picked() {
                crate::log("GetFolder");
                if let Some(dir) = Path::new(&first).parent() {
                    return item_for(&dir.to_string_lossy());
                }
            }
            // SAFETY: delegates `GetFolder` to Windows' real dialog.
            unsafe { self.real.GetFolder() }
        }

        fn GetCurrentSelection(&self) -> Result<IShellItem> {
            trace("GetCurrentSelection");
            let probe = self.st.borrow().probe.clone();
            if let Some(path) = probe {
                return item_for(&path);
            }
            if let Some(first) = self.first_picked() {
                return item_for(&first);
            }
            // SAFETY: delegates `GetCurrentSelection` to Windows' real dialog.
            unsafe { self.real.GetCurrentSelection() }
        }

        fn SetFileName(&self, name: &PCWSTR) -> Result<()> {
            trace("SetFileName");
            self.st.borrow_mut().file_name = wstr(name);
            // SAFETY: forwards `SetFileName` to Windows' real dialog.
            unsafe { self.real.SetFileName(*name) }
        }

        fn GetFileName(&self) -> Result<PWSTR> {
            trace("GetFileName");
            let name = {
                let st = self.st.borrow();
                (st.probe.is_some() || st.result.is_some() || st.showing_owner.is_some())
                    .then(|| st.file_name.clone())
            };
            if let Some(text) = name {
                return co_string(&text);
            }
            // SAFETY: delegates `GetFileName` to Windows' real dialog.
            unsafe { self.real.GetFileName() }
        }

        fn SetTitle(&self, title: &PCWSTR) -> Result<()> {
            trace("SetTitle");
            self.st.borrow_mut().title = wstr(title);
            // SAFETY: forwards `SetTitle` to Windows' real dialog.
            unsafe { self.real.SetTitle(*title) }
        }

        fn SetOkButtonLabel(&self, text: &PCWSTR) -> Result<()> {
            trace("SetOkButtonLabel");
            self.st.borrow_mut().ok_label = wstr(text);
            // SAFETY: forwards `SetOkButtonLabel` to Windows' real dialog.
            unsafe { self.real.SetOkButtonLabel(*text) }
        }

        fn SetFileNameLabel(&self, label: &PCWSTR) -> Result<()> {
            trace("SetFileNameLabel");
            // SAFETY: forwards `SetFileNameLabel` to Windows' real dialog.
            unsafe { self.real.SetFileNameLabel(*label) }
        }

        fn GetResult(&self) -> Result<IShellItem> {
            trace("GetResult");
            if let Some(first) = self.first_picked() {
                let res = item_for(&first);
                let is_fs = res
                    .as_ref()
                    .ok()
                    .and_then(|item| {
                        // SAFETY: checks whether the returned item carries `SFGAO_FILESYSTEM`.
                        unsafe { item.GetAttributes(SFGAO_FILESYSTEM) }.ok()
                    })
                    .is_some_and(|attrs| attrs.0 & SFGAO_FILESYSTEM.0 != 0);
                crate::log(&format!(
                    "GetResult -> {}, filesystem item: {is_fs}",
                    if res.is_ok() { "ok" } else { "FAILED" }
                ));
                return res;
            }
            // SAFETY: delegates `GetResult` to Windows' real dialog.
            unsafe { self.real.GetResult() }
        }

        fn AddPlace(&self, psi: Ref<IShellItem>, fdap: FDAP) -> Result<()> {
            trace("AddPlace");
            let item = psi.ok()?;
            // SAFETY: forwards `AddPlace` to Windows' real dialog.
            unsafe { self.real.AddPlace(item, fdap) }
        }

        fn SetDefaultExtension(&self, ext: &PCWSTR) -> Result<()> {
            trace("SetDefaultExtension");
            self.st.borrow_mut().default_ext = wstr(ext);
            // SAFETY: forwards `SetDefaultExtension` to Windows' real dialog.
            unsafe { self.real.SetDefaultExtension(*ext) }
        }

        fn Close(&self, hr: HRESULT) -> Result<()> {
            trace("Close");
            // SAFETY: forwards `Close` to Windows' real dialog.
            unsafe { self.real.Close(hr) }
        }

        fn SetClientGuid(&self, guid: *const GUID) -> Result<()> {
            trace("SetClientGuid");
            if guid.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: `guid` is non-null and valid for this COM call.
            let copied = unsafe { *guid };
            // SAFETY: forwards `SetClientGuid` to Windows' real dialog.
            unsafe { self.real.SetClientGuid(&raw const copied) }
        }

        fn ClearClientData(&self) -> Result<()> {
            trace("ClearClientData");
            // SAFETY: forwards `ClearClientData` to Windows' real dialog.
            unsafe { self.real.ClearClientData() }
        }

        fn SetFilter(&self, filter: Ref<IShellItemFilter>) -> Result<()> {
            trace("SetFilter");
            let f = filter.ok()?;
            // SAFETY: forwards `SetFilter` to Windows' real dialog.
            unsafe { self.real.SetFilter(f) }
        }
    }

    impl IFileOpenDialog_Impl for Dialog_Impl {
        fn GetResults(&self) -> Result<IShellItemArray> {
            trace("GetResults");
            if let Some(paths) = self.picked() {
                let array = items_for(&paths);
                crate::log(&format!(
                    "GetResults -> {}",
                    if array.is_ok() { "ok" } else { "FAILED" }
                ));
                return array;
            }
            let open: IFileOpenDialog = self.real.cast()?;
            // SAFETY: delegates `GetResults` to Windows' real dialog.
            unsafe { open.GetResults() }
        }

        fn GetSelectedItems(&self) -> Result<IShellItemArray> {
            trace("GetSelectedItems");
            if let Some(paths) = self.picked() {
                return items_for(&paths);
            }
            let open: IFileOpenDialog = self.real.cast()?;
            // SAFETY: delegates `GetSelectedItems` to Windows' real dialog.
            unsafe { open.GetSelectedItems() }
        }
    }

    impl IFileSaveDialog_Impl for Dialog_Impl {
        fn SetSaveAsItem(&self, psi: Ref<IShellItem>) -> Result<()> {
            trace("SetSaveAsItem");
            let item = psi.ok()?;
            if let Some(path_str) = item_path(item) {
                let path = Path::new(&path_str);
                let mut st = self.st.borrow_mut();
                st.folder = path.parent().map(|d| d.to_string_lossy().into_owned());
                st.file_name = path
                    .file_name()
                    .map_or_default(|n| n.to_string_lossy().into_owned());
            }
            let save: IFileSaveDialog = self.real.cast()?;
            // SAFETY: forwards `SetSaveAsItem` to Windows' real dialog.
            unsafe { save.SetSaveAsItem(item) }
        }

        fn SetProperties(&self, store: Ref<IPropertyStore>) -> Result<()> {
            trace("SetProperties");
            let prop = store.ok()?;
            self.st.borrow_mut().properties = Some(prop.clone());
            let save: IFileSaveDialog = self.real.cast()?;
            // SAFETY: forwards `SetProperties` to Windows' real dialog.
            unsafe { save.SetProperties(prop) }
        }

        fn SetCollectedProperties(
            &self,
            list: Ref<IPropertyDescriptionList>,
            append_default: WBOOL,
        ) -> Result<()> {
            trace("SetCollectedProperties");
            let save: IFileSaveDialog = self.real.cast()?;
            let desc = list.ok()?;
            // SAFETY: forwards `SetCollectedProperties` to Windows' real dialog.
            unsafe { save.SetCollectedProperties(desc, append_default.as_bool()) }
        }

        fn GetProperties(&self) -> Result<IPropertyStore> {
            trace("GetProperties");
            let picked = self.st.borrow().result.is_some();
            if picked {
                if let Some(store) = self.st.borrow().properties.clone() {
                    return Ok(store);
                }
                let mut ptr: *mut c_void = std::ptr::null_mut();
                // SAFETY: allocates an empty in-memory `IPropertyStore` for callers such as print
                // drivers that query `GetProperties` after a Save dialog succeeds.
                unsafe { PSCreateMemoryPropertyStore(&IPropertyStore::IID, &raw mut ptr) }?;
                // SAFETY: `PSCreateMemoryPropertyStore` succeeded and initialized `ptr`.
                return Ok(unsafe { IPropertyStore::from_raw(ptr) });
            }
            let save: IFileSaveDialog = self.real.cast()?;
            // SAFETY: delegates `GetProperties` to Windows' real dialog.
            unsafe { save.GetProperties() }
        }

        fn ApplyProperties(
            &self,
            psi: Ref<IShellItem>,
            store: Ref<IPropertyStore>,
            hwnd: HWND,
            sink: Ref<IFileOperationProgressSink>,
        ) -> Result<()> {
            trace("ApplyProperties");
            let save: IFileSaveDialog = self.real.cast()?;
            let item = psi.ok()?;
            let prop = store.ok()?;
            // SAFETY: delegates `ApplyProperties` to Windows' real dialog.
            unsafe { save.ApplyProperties(item, prop, hwnd, sink.as_ref()) }
        }
    }

    /// Relays events from Windows' real dialog back to the app's sink while presenting our wrapper
    /// pointer (`me` / `me_custom`) so apps checking pointer identity still recognize their dialog.
    #[implement(IFileDialogEvents, IFileDialogControlEvents)]
    struct Relay {
        app: IFileDialogEvents,
        me: *mut c_void,
        me_custom: *mut c_void,
    }

    fn pass(hr: HRESULT) -> Result<()> {
        if hr == S_OK {
            Ok(())
        } else {
            Err(windows::core::Error::from_hresult(hr))
        }
    }

    impl IFileDialogEvents_Impl for Relay_Impl {
        fn OnFileOk(&self, _: Ref<IFileDialog>) -> Result<()> {
            // SAFETY: relays `OnFileOk` to the app's sink with our wrapper's `IFileDialog` pointer.
            pass(unsafe {
                (Interface::vtable(&self.app).OnFileOk)(Interface::as_raw(&self.app), self.me)
            })
        }

        fn OnFolderChanging(&self, _: Ref<IFileDialog>, folder: Ref<IShellItem>) -> Result<()> {
            let folder_ptr = folder
                .as_ref()
                .map_or(std::ptr::null_mut(), Interface::as_raw);
            // SAFETY: relays `OnFolderChanging` to the app's sink.
            pass(unsafe {
                (Interface::vtable(&self.app).OnFolderChanging)(
                    Interface::as_raw(&self.app),
                    self.me,
                    folder_ptr,
                )
            })
        }

        fn OnFolderChange(&self, _: Ref<IFileDialog>) -> Result<()> {
            // SAFETY: relays `OnFolderChange` to the app's sink.
            pass(unsafe {
                (Interface::vtable(&self.app).OnFolderChange)(Interface::as_raw(&self.app), self.me)
            })
        }

        fn OnSelectionChange(&self, _: Ref<IFileDialog>) -> Result<()> {
            // SAFETY: relays `OnSelectionChange` to the app's sink.
            pass(unsafe {
                (Interface::vtable(&self.app).OnSelectionChange)(
                    Interface::as_raw(&self.app),
                    self.me,
                )
            })
        }

        fn OnShareViolation(
            &self,
            _: Ref<IFileDialog>,
            item: Ref<IShellItem>,
        ) -> Result<FDE_SHAREVIOLATION_RESPONSE> {
            let item_ptr = item
                .as_ref()
                .map_or(std::ptr::null_mut(), Interface::as_raw);
            let mut resp = FDE_SHAREVIOLATION_RESPONSE::default();
            // SAFETY: relays `OnShareViolation` to the app's sink.
            pass(unsafe {
                (Interface::vtable(&self.app).OnShareViolation)(
                    Interface::as_raw(&self.app),
                    self.me,
                    item_ptr,
                    &raw mut resp,
                )
            })
            .map(|()| resp)
        }

        fn OnTypeChange(&self, _: Ref<IFileDialog>) -> Result<()> {
            // SAFETY: relays `OnTypeChange` to the app's sink.
            pass(unsafe {
                (Interface::vtable(&self.app).OnTypeChange)(Interface::as_raw(&self.app), self.me)
            })
        }

        fn OnOverwrite(
            &self,
            _: Ref<IFileDialog>,
            item: Ref<IShellItem>,
        ) -> Result<FDE_OVERWRITE_RESPONSE> {
            let item_ptr = item
                .as_ref()
                .map_or(std::ptr::null_mut(), Interface::as_raw);
            let mut resp = FDE_OVERWRITE_RESPONSE::default();
            // SAFETY: relays `OnOverwrite` to the app's sink.
            pass(unsafe {
                (Interface::vtable(&self.app).OnOverwrite)(
                    Interface::as_raw(&self.app),
                    self.me,
                    item_ptr,
                    &raw mut resp,
                )
            })
            .map(|()| resp)
        }
    }

    impl IFileDialogControlEvents_Impl for Relay_Impl {
        fn OnItemSelected(&self, _: Ref<IFileDialogCustomize>, id: u32, item: u32) -> Result<()> {
            let Ok(ctrl) = self.app.cast::<IFileDialogControlEvents>() else {
                return Err(E_NOTIMPL.into());
            };
            // SAFETY: relays `OnItemSelected` to the app's control-events sink.
            pass(unsafe {
                (Interface::vtable(&ctrl).OnItemSelected)(
                    Interface::as_raw(&ctrl),
                    self.me_custom,
                    id,
                    item,
                )
            })
        }

        fn OnButtonClicked(&self, _: Ref<IFileDialogCustomize>, id: u32) -> Result<()> {
            let Ok(ctrl) = self.app.cast::<IFileDialogControlEvents>() else {
                return Err(E_NOTIMPL.into());
            };
            // SAFETY: relays `OnButtonClicked` to the app's control-events sink.
            pass(unsafe {
                (Interface::vtable(&ctrl).OnButtonClicked)(
                    Interface::as_raw(&ctrl),
                    self.me_custom,
                    id,
                )
            })
        }

        fn OnCheckButtonToggled(
            &self,
            _: Ref<IFileDialogCustomize>,
            id: u32,
            checked: WBOOL,
        ) -> Result<()> {
            let Ok(ctrl) = self.app.cast::<IFileDialogControlEvents>() else {
                return Err(E_NOTIMPL.into());
            };
            // SAFETY: relays `OnCheckButtonToggled` to the app's control-events sink.
            pass(unsafe {
                (Interface::vtable(&ctrl).OnCheckButtonToggled)(
                    Interface::as_raw(&ctrl),
                    self.me_custom,
                    id,
                    checked,
                )
            })
        }

        fn OnControlActivating(&self, _: Ref<IFileDialogCustomize>, id: u32) -> Result<()> {
            let Ok(ctrl) = self.app.cast::<IFileDialogControlEvents>() else {
                return Err(E_NOTIMPL.into());
            };
            // SAFETY: relays `OnControlActivating` to the app's control-events sink.
            pass(unsafe {
                (Interface::vtable(&ctrl).OnControlActivating)(
                    Interface::as_raw(&ctrl),
                    self.me_custom,
                    id,
                )
            })
        }
    }

    macro_rules! custom {
        ($self:ident, $call:expr) => {{
            let c: IFileDialogCustomize = $self.real.cast()?;
            // SAFETY: delegates `IFileDialogCustomize` call directly to Windows' real dialog.
            unsafe { $call(c) }
        }};
    }

    impl IFileDialogCustomize_Impl for Dialog_Impl {
        fn EnableOpenDropDown(&self, id: u32) -> Result<()> {
            crate::log(&format!("customize: EnableOpenDropDown(id={id})"));
            let res = custom!(self, |c: IFileDialogCustomize| c.EnableOpenDropDown(id));
            if res.is_ok() {
                self.st.borrow_mut().controls.push(TrackedControl {
                    id,
                    group_id: None,
                    label: String::new(),
                    visible: true,
                    enabled: true,
                    kind: TrackedKind::OpenDropDown {
                        items: Vec::new(),
                        selected: None,
                    },
                });
            }
            res
        }
        fn AddMenu(&self, id: u32, label: &PCWSTR) -> Result<()> {
            let text = clean_label(&wstr(label));
            crate::log(&format!("customize: AddMenu(id={id}, label={text:?})"));
            custom!(self, |c: IFileDialogCustomize| c.AddMenu(id, *label))
        }
        fn AddPushButton(&self, id: u32, label: &PCWSTR) -> Result<()> {
            let text = clean_label(&wstr(label));
            crate::log(&format!(
                "customize: AddPushButton(id={id}, label={text:?})"
            ));
            custom!(self, |c: IFileDialogCustomize| c.AddPushButton(id, *label))
        }
        fn AddComboBox(&self, id: u32) -> Result<()> {
            crate::log(&format!("customize: AddComboBox(id={id})"));
            let res = custom!(self, |c: IFileDialogCustomize| c.AddComboBox(id));
            if res.is_ok() {
                let mut st = self.st.borrow_mut();
                let group_id = st.active_group;
                st.controls.push(TrackedControl {
                    id,
                    group_id,
                    label: String::new(),
                    visible: true,
                    enabled: true,
                    kind: TrackedKind::Select {
                        items: Vec::new(),
                        selected: None,
                    },
                });
            }
            res
        }
        fn AddRadioButtonList(&self, id: u32) -> Result<()> {
            crate::log(&format!("customize: AddRadioButtonList(id={id})"));
            let res = custom!(self, |c: IFileDialogCustomize| c.AddRadioButtonList(id));
            if res.is_ok() {
                let mut st = self.st.borrow_mut();
                let group_id = st.active_group;
                st.controls.push(TrackedControl {
                    id,
                    group_id,
                    label: String::new(),
                    visible: true,
                    enabled: true,
                    kind: TrackedKind::Select {
                        items: Vec::new(),
                        selected: None,
                    },
                });
            }
            res
        }
        fn AddCheckButton(&self, id: u32, label: &PCWSTR, checked: WBOOL) -> Result<()> {
            let text = clean_label(&wstr(label));
            crate::log(&format!(
                "customize: AddCheckButton(id={id}, label={text:?}, checked={})",
                checked.as_bool()
            ));
            let res = custom!(self, |c: IFileDialogCustomize| {
                c.AddCheckButton(id, *label, checked.as_bool())
            });
            if res.is_ok() {
                let mut st = self.st.borrow_mut();
                let group_id = st.active_group;
                st.controls.push(TrackedControl {
                    id,
                    group_id,
                    label: text,
                    visible: true,
                    enabled: true,
                    kind: TrackedKind::Check {
                        checked: checked.as_bool(),
                    },
                });
            }
            res
        }
        fn AddEditBox(&self, id: u32, text: &PCWSTR) -> Result<()> {
            let val = wstr(text);
            crate::log(&format!("customize: AddEditBox(id={id}, text={val:?})"));
            let res = custom!(self, |c: IFileDialogCustomize| c.AddEditBox(id, *text));
            if res.is_ok() {
                let mut st = self.st.borrow_mut();
                let group_id = st.active_group;
                st.controls.push(TrackedControl {
                    id,
                    group_id,
                    label: String::new(),
                    visible: true,
                    enabled: true,
                    kind: TrackedKind::Edit { text: val },
                });
            }
            res
        }
        fn AddSeparator(&self, id: u32) -> Result<()> {
            crate::log(&format!("customize: AddSeparator(id={id})"));
            custom!(self, |c: IFileDialogCustomize| c.AddSeparator(id))
        }
        fn AddText(&self, id: u32, text: &PCWSTR) -> Result<()> {
            let val = clean_label(&wstr(text));
            crate::log(&format!("customize: AddText(id={id}, text={val:?})"));
            let res = custom!(self, |c: IFileDialogCustomize| c.AddText(id, *text));
            if res.is_ok() {
                let mut st = self.st.borrow_mut();
                let group_id = st.active_group;
                st.controls.push(TrackedControl {
                    id,
                    group_id,
                    label: val,
                    visible: true,
                    enabled: true,
                    kind: TrackedKind::Text,
                });
            }
            res
        }
        fn SetControlLabel(&self, id: u32, label: &PCWSTR) -> Result<()> {
            let res = custom!(self, |c: IFileDialogCustomize| c
                .SetControlLabel(id, *label));
            if res.is_ok() {
                let text = clean_label(&wstr(label));
                let mut st = self.st.borrow_mut();
                if let Some(group) = st.groups.get_mut(&id) {
                    group.label = text;
                } else if let Some(ctrl) = st.controls.iter_mut().find(|c| c.id == id) {
                    ctrl.label = text;
                }
            }
            res
        }
        fn GetControlState(&self, id: u32) -> Result<CDCONTROLSTATEF> {
            custom!(self, |c: IFileDialogCustomize| c.GetControlState(id))
        }
        fn SetControlState(&self, id: u32, state: CDCONTROLSTATEF) -> Result<()> {
            trace("SetControlState");
            let res = custom!(self, |c: IFileDialogCustomize| c.SetControlState(id, state));
            if res.is_ok() {
                let visible = state.0 & CDCS_VISIBLE.0 != 0;
                let enabled = state.0 & CDCS_ENABLED.0 != 0;
                let mut st = self.st.borrow_mut();
                if let Some(group) = st.groups.get_mut(&id) {
                    group.visible = visible;
                    group.enabled = enabled;
                }
                if let Some(ctrl) = st.controls.iter_mut().find(|c| c.id == id) {
                    ctrl.visible = visible;
                    ctrl.enabled = enabled;
                }
            }
            res
        }
        fn GetEditBoxText(&self, id: u32) -> Result<*mut u16> {
            let tracked = {
                let st = self.st.borrow();
                (st.result.is_some() || st.showing_owner.is_some()).then(|| {
                    st.controls.iter().find_map(|c| {
                        (c.id == id).then_some(&c.kind).and_then(|k| match k {
                            TrackedKind::Edit { text } => Some(text.clone()),
                            _ => None,
                        })
                    })
                })
            }
            .flatten();
            if let Some(text) = tracked {
                return co_string(&text).map(|p| p.0);
            }
            custom!(self, |c: IFileDialogCustomize| c.GetEditBoxText(id))
        }
        fn SetEditBoxText(&self, id: u32, text: &PCWSTR) -> Result<()> {
            let res = custom!(self, |c: IFileDialogCustomize| c.SetEditBoxText(id, *text));
            if res.is_ok() {
                let val = wstr(text);
                let mut st = self.st.borrow_mut();
                if let Some(ctrl) = st.controls.iter_mut().find(|c| c.id == id)
                    && let TrackedKind::Edit { text: cur } = &mut ctrl.kind
                {
                    *cur = val;
                }
            }
            res
        }
        fn GetCheckButtonState(&self, id: u32) -> Result<WBOOL> {
            let tracked = {
                let st = self.st.borrow();
                (st.result.is_some() || st.showing_owner.is_some()).then(|| {
                    st.controls.iter().find_map(|c| {
                        (c.id == id).then_some(&c.kind).and_then(|k| match k {
                            TrackedKind::Check { checked } => Some(*checked),
                            _ => None,
                        })
                    })
                })
            }
            .flatten();
            if let Some(checked) = tracked {
                return Ok(WBOOL::from(checked));
            }
            custom!(self, |c: IFileDialogCustomize| c.GetCheckButtonState(id))
        }
        fn SetCheckButtonState(&self, id: u32, checked: WBOOL) -> Result<()> {
            let res = custom!(self, |c: IFileDialogCustomize| {
                c.SetCheckButtonState(id, checked.as_bool())
            });
            if res.is_ok() {
                let mut st = self.st.borrow_mut();
                if let Some(ctrl) = st.controls.iter_mut().find(|c| c.id == id)
                    && let TrackedKind::Check { checked: val } = &mut ctrl.kind
                {
                    *val = checked.as_bool();
                }
            }
            res
        }
        fn AddControlItem(&self, id: u32, item: u32, label: &PCWSTR) -> Result<()> {
            let res = custom!(self, |c: IFileDialogCustomize| {
                c.AddControlItem(id, item, *label)
            });
            if res.is_ok() {
                let text = clean_label(&wstr(label));
                let mut st = self.st.borrow_mut();
                if let Some(ctrl) = st.controls.iter_mut().find(|c| c.id == id)
                    && let TrackedKind::Select { items, .. }
                    | TrackedKind::OpenDropDown { items, .. } = &mut ctrl.kind
                {
                    items.push(TrackedOption {
                        id: item,
                        label: text,
                        visible: true,
                    });
                }
            }
            res
        }
        fn RemoveControlItem(&self, id: u32, item: u32) -> Result<()> {
            let res = custom!(self, |c: IFileDialogCustomize| c
                .RemoveControlItem(id, item));
            if res.is_ok() {
                let mut st = self.st.borrow_mut();
                if let Some(ctrl) = st.controls.iter_mut().find(|c| c.id == id)
                    && let TrackedKind::Select { items, selected }
                    | TrackedKind::OpenDropDown { items, selected } = &mut ctrl.kind
                {
                    items.retain(|opt| opt.id != item);
                    if *selected == Some(item) {
                        *selected = None;
                    }
                }
            }
            res
        }
        fn RemoveAllControlItems(&self, id: u32) -> Result<()> {
            let res = custom!(self, |c: IFileDialogCustomize| c.RemoveAllControlItems(id));
            if res.is_ok() {
                let mut st = self.st.borrow_mut();
                if let Some(ctrl) = st.controls.iter_mut().find(|c| c.id == id)
                    && let TrackedKind::Select { items, selected }
                    | TrackedKind::OpenDropDown { items, selected } = &mut ctrl.kind
                {
                    items.clear();
                    *selected = None;
                }
            }
            res
        }
        fn GetControlItemState(&self, id: u32, item: u32) -> Result<CDCONTROLSTATEF> {
            custom!(self, |c: IFileDialogCustomize| {
                c.GetControlItemState(id, item)
            })
        }
        fn SetControlItemState(&self, id: u32, item: u32, state: CDCONTROLSTATEF) -> Result<()> {
            let res = custom!(self, |c: IFileDialogCustomize| {
                c.SetControlItemState(id, item, state)
            });
            if res.is_ok() {
                let visible = state.0 & CDCS_VISIBLE.0 != 0;
                let mut st = self.st.borrow_mut();
                if let Some(ctrl) = st.controls.iter_mut().find(|c| c.id == id)
                    && let TrackedKind::Select { items, .. }
                    | TrackedKind::OpenDropDown { items, .. } = &mut ctrl.kind
                    && let Some(opt) = items.iter_mut().find(|o| o.id == item)
                {
                    opt.visible = visible;
                }
            }
            res
        }
        fn GetSelectedControlItem(&self, id: u32) -> Result<u32> {
            let tracked = {
                let st = self.st.borrow();
                (st.result.is_some() || st.showing_owner.is_some()).then(|| {
                    st.controls.iter().find_map(|c| {
                        (c.id == id).then_some(&c.kind).and_then(|k| match k {
                            TrackedKind::Select { selected, .. }
                            | TrackedKind::OpenDropDown { selected, .. } => *selected,
                            _ => None,
                        })
                    })
                })
            }
            .flatten();
            if let Some(item) = tracked {
                return Ok(item);
            }
            custom!(self, |c: IFileDialogCustomize| c.GetSelectedControlItem(id))
        }
        fn SetSelectedControlItem(&self, id: u32, item: u32) -> Result<()> {
            let res = custom!(self, |c: IFileDialogCustomize| {
                c.SetSelectedControlItem(id, item)
            });
            if res.is_ok() {
                let mut st = self.st.borrow_mut();
                if let Some(ctrl) = st.controls.iter_mut().find(|c| c.id == id)
                    && let TrackedKind::Select { selected, .. }
                    | TrackedKind::OpenDropDown { selected, .. } = &mut ctrl.kind
                {
                    *selected = Some(item);
                }
            }
            res
        }
        fn StartVisualGroup(&self, id: u32, label: &PCWSTR) -> Result<()> {
            let text = clean_label(&wstr(label));
            crate::log(&format!(
                "customize: StartVisualGroup(id={id}, label={text:?})"
            ));
            let res = custom!(self, |c: IFileDialogCustomize| c
                .StartVisualGroup(id, *label));
            if res.is_ok() {
                let mut st = self.st.borrow_mut();
                st.groups.insert(
                    id,
                    GroupState {
                        label: text,
                        visible: true,
                        enabled: true,
                    },
                );
                st.active_group = Some(id);
            }
            res
        }
        fn EndVisualGroup(&self) -> Result<()> {
            let res = custom!(self, |c: IFileDialogCustomize| c.EndVisualGroup());
            if res.is_ok() {
                self.st.borrow_mut().active_group = None;
            }
            res
        }
        fn MakeProminent(&self, id: u32) -> Result<()> {
            custom!(self, |c: IFileDialogCustomize| c.MakeProminent(id))
        }
        fn SetControlItemText(&self, id: u32, item: u32, label: &PCWSTR) -> Result<()> {
            let res = custom!(self, |c: IFileDialogCustomize| {
                c.SetControlItemText(id, item, *label)
            });
            if res.is_ok() {
                let text = clean_label(&wstr(label));
                let mut st = self.st.borrow_mut();
                if let Some(ctrl) = st.controls.iter_mut().find(|c| c.id == id)
                    && let TrackedKind::Select { items, .. }
                    | TrackedKind::OpenDropDown { items, .. } = &mut ctrl.kind
                    && let Some(opt) = items.iter_mut().find(|o| o.id == item)
                {
                    opt.label = text;
                }
            }
            res
        }
    }

    /// Processes that always receive Windows' genuine dialog object untouched.
    const UNTOUCHED: [&str; 4] = [
        "arke.exe",
        "PickerHost.exe",
        "SLDWORKS.exe",
        "WindowsTerminal.exe",
    ];

    /// Injected DLP modules known to hook Windows' internal dialog object layout.
    const HOOKED_BY: [PCWSTR; 2] = [w!("SecurityEv_x64.dll"), w!("SecurityEv.dll")];

    /// Windows shell processes that bypass our factory completely at `DllGetClassObject`.
    const SHELL: [&str; 12] = [
        "explorer.exe",
        "sihost.exe",
        "ShellExperienceHost.exe",
        "StartMenuExperienceHost.exe",
        "ShellHost.exe",
        "SearchHost.exe",
        "SearchApp.exe",
        "TextInputHost.exe",
        "ApplicationFrameHost.exe",
        "RuntimeBroker.exe",
        "LockApp.exe",
        "taskhostw.exe",
    ];

    fn is_shell(exe: &str) -> bool {
        SHELL.iter().any(|s| exe.eq_ignore_ascii_case(s))
    }

    fn hooked_by() -> Option<String> {
        HOOKED_BY
            .iter()
            .find(|module| {
                // SAFETY: checks whether a DLL by this NUL-terminated name is loaded in-process.
                unsafe { GetModuleHandleW(**module) }.is_ok()
            })
            .map(wstr)
    }

    #[implement(IClassFactory)]
    struct Factory {
        save: bool,
    }

    impl IClassFactory_Impl for Factory_Impl {
        fn CreateInstance(
            &self,
            outer: Ref<IUnknown>,
            iid: *const GUID,
            object: *mut *mut c_void,
        ) -> Result<()> {
            catch_com(|| {
                if object.is_null() || iid.is_null() {
                    return Err(E_POINTER.into());
                }
                // SAFETY: `object` is a valid non-null COM out pointer.
                unsafe { *object = std::ptr::null_mut() };
                if outer.is_some() {
                    return Err(CLASS_E_NOAGGREGATION.into());
                }
                let exe = exe_name();
                let listed = || {
                    crate::proto::windows_apps_path()
                        .and_then(|p| std::fs::read_to_string(p).ok())
                        .is_some_and(|text| crate::proto::windows_app_listed(&text, &exe))
                };
                let env_bypass = || {
                    crate::env_bypass_enabled(std::env::var("ARKE_WINDOWS_DIALOG").ok().as_deref())
                };
                if let Some(reason) = UNTOUCHED
                    .iter()
                    .copied()
                    .find(|app| exe.eq_ignore_ascii_case(app))
                    .or_else(|| env_bypass().then_some("ARKE_WINDOWS_DIALOG"))
                    .or_else(|| listed().then_some("excluded by user"))
                {
                    crate::log(&format!("create: {reason}, Windows dialog"));
                    let real = real_dialog(if self.save {
                        &FileSaveDialog
                    } else {
                        &FileOpenDialog
                    })?;
                    // SAFETY: queries the real `IFileDialog` for caller's `iid` into `object`.
                    return unsafe { real.query(iid, object) }.ok();
                }
                let unk = make(self.save)?;
                // SAFETY: queries our wrapper object for caller's `iid` into `object`.
                unsafe { unk.query(iid, object) }.ok()
            })
        }

        fn LockServer(&self, _lock: WBOOL) -> Result<()> {
            Ok(())
        }
    }

    /// Standard COM in-process server entry point for `FileOpenDialog` and `FileSaveDialog`.
    ///
    /// # Safety
    /// Called by Windows COM with valid `clsid`, `iid`, and `out` pointers.
    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn DllGetClassObject(
        clsid: *const GUID,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        catch_hresult(|| {
            if clsid.is_null() || iid.is_null() || out.is_null() {
                return E_POINTER;
            }
            // SAFETY: `out` is verified non-null and writable per COM contract.
            unsafe { *out = std::ptr::null_mut() };
            // SAFETY: `clsid` is verified non-null and readable per COM contract.
            let requested = unsafe { *clsid };
            let save = match requested {
                c if c == FileOpenDialog => false,
                c if c == FileSaveDialog => true,
                _ => return CLASS_E_CLASSNOTAVAILABLE,
            };
            let exe = exe_name();
            if is_shell(&exe) || exe.eq_ignore_ascii_case("arke.exe") {
                return match comdlg32_class_object() {
                    // SAFETY: forwards directly to `comdlg32.dll!DllGetClassObject`.
                    Ok(f) => unsafe { f(clsid, iid, out) },
                    Err(err) => err.code(),
                };
            }
            if let Some(module) = hooked_by() {
                crate::log(&format!("create: {module} loaded, Windows dialog class"));
                return match comdlg32_class_object() {
                    // SAFETY: forwards directly to `comdlg32.dll!DllGetClassObject`.
                    Ok(f) => unsafe { f(clsid, iid, out) },
                    Err(err) => err.code(),
                };
            }
            let factory: IClassFactory = Factory { save }.into();
            // SAFETY: queries our class factory for `iid` into `out`.
            unsafe { factory.query(iid, out) }
        })
    }

    /// Standard COM unload hook: keeps the tiny DLL resident while the process may hold objects.
    #[unsafe(no_mangle)]
    pub extern "system" fn DllCanUnloadNow() -> HRESULT {
        S_FALSE
    }

    #[cfg(test)]
    pub(super) mod tests {
        use super::*;
        use std::rc::Rc;
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        use windows::Win32::System::SystemServices::SFGAO_FOLDER;
        use windows::Win32::UI::Shell::{
            CDCS_ENABLED, CDCS_INACTIVE, CDCS_VISIBLE, FDEOR_DEFAULT, FDESVR_DEFAULT,
            FOS_NOCHANGEDIR, SIGDN_DESKTOPABSOLUTEPARSING,
        };

        thread_local! {
            pub static CANNED: RefCell<Option<crate::proto::Response>> = const { RefCell::new(None) };
            pub static LAST_REQUEST: RefCell<Option<Request>> = const { RefCell::new(None) };
            pub static LIVE_EVENTS: RefCell<Vec<ClientMsg>> = const { RefCell::new(Vec::new()) };
            pub static SYNC_LOG: RefCell<Vec<DialogSync>> = const { RefCell::new(Vec::new()) };
        }

        #[test]
        fn dialog_rejects_inspectable_agile_and_marshal() {
            const REJECTED: [GUID; 3] = [
                IInspectable::IID,
                GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90), // IAgileObject
                GUID::from_u128(0x00000003_0000_0000_c000_000000000046), // IMarshal
            ];
            // SAFETY: initializes STA COM for this test thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            for save in [false, true] {
                let unk = make(save).unwrap();
                let forms: [IUnknown; 4] = [
                    unk.clone(),
                    unk.cast::<IFileDialog>().unwrap().cast().unwrap(),
                    unk.cast::<IFileDialogCustomize>().unwrap().into(),
                    unk.cast::<IOleWindow>().unwrap().into(),
                ];
                for form in &forms {
                    for iid in REJECTED {
                        let mut ptr = std::ptr::null_mut();
                        // SAFETY: probes unsupported COM interfaces.
                        let hr = unsafe { form.query(&raw const iid, &raw mut ptr) };
                        assert_eq!(hr, E_NOINTERFACE);
                        assert!(ptr.is_null());
                    }
                }
                let custom: IFileDialogCustomize = unk.cast().unwrap();
                assert_eq!(custom.cast::<IUnknown>().unwrap(), unk);
                let dialog: IFileDialog = custom.cast().unwrap();
                // SAFETY: tests basic setter/getter roundtrip on our wrapper.
                unsafe { dialog.SetTitle(w!("arke-dialog test")) }.unwrap();
                // SAFETY: sets `FOS_NOCHANGEDIR`.
                unsafe { dialog.SetOptions(FOS_NOCHANGEDIR) }.unwrap();
                // SAFETY: reads options back.
                let opts = unsafe { dialog.GetOptions() }.unwrap();
                assert!(opts.contains(FOS_NOCHANGEDIR));
            }
        }

        fn canonical_tempdir() -> (tempfile::TempDir, PathBuf) {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().canonicalize().map_or_else(
                |_| tmp.path().to_path_buf(),
                |p| PathBuf::from(p.to_string_lossy().trim_start_matches(r"\\?\")),
            );
            (tmp, dir)
        }

        #[test]
        fn picked_items_carry_sfgao_filesystem() {
            let (_tmp, dir) = canonical_tempdir();
            let not_yet = dir.join("new file.txt");
            // SAFETY: initializes STA COM for this test thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let paths = vec![
                dir.to_string_lossy().into_owned(),
                not_yet.to_string_lossy().into_owned(),
            ];
            let arr = items_for(&paths).unwrap();
            // SAFETY: queries item count on valid `IShellItemArray`.
            assert_eq!(unsafe { arr.GetCount() }.unwrap(), 2);
            // SAFETY: reads item 0.
            let folder = unsafe { arr.GetItemAt(0) }.unwrap();
            // SAFETY: reads filesystem/folder attributes.
            let attrs = unsafe { folder.GetAttributes(SFGAO_FILESYSTEM | SFGAO_FOLDER) }.unwrap();
            assert!(attrs.contains(SFGAO_FILESYSTEM) && attrs.contains(SFGAO_FOLDER));
            assert_eq!(item_path(&folder).map(PathBuf::from), Some(dir));
            // SAFETY: reads item 1 (non-existent Save target).
            let file = unsafe { arr.GetItemAt(1) }.unwrap();
            // SAFETY: verifies `SFGAO_FILESYSTEM` on non-existent target.
            let file_attrs = unsafe { file.GetAttributes(SFGAO_FILESYSTEM) }.unwrap();
            assert!(file_attrs.contains(SFGAO_FILESYSTEM));
            assert_eq!(item_path(&file).map(PathBuf::from), Some(not_yet));
        }

        #[test]
        fn shell_processes_are_detected() {
            for exe in [
                "explorer.exe",
                "EXPLORER.EXE",
                "sihost.exe",
                "StartMenuExperienceHost.exe",
                "SearchHost.exe",
            ] {
                assert!(is_shell(exe), "{exe}");
            }
            for exe in ["notepad.exe", "chrome.exe", "arke.exe", ""] {
                assert!(!is_shell(exe), "{exe}");
            }
        }

        #[implement(IFileDialogEvents)]
        struct WpfLike {
            got: Rc<RefCell<Option<(isize, String)>>>,
        }

        impl IFileDialogEvents_Impl for WpfLike_Impl {
            fn OnFileOk(&self, pfd: Ref<IFileDialog>) -> Result<()> {
                let d = pfd.ok()?;
                let ole: IOleWindow = d.cast()?;
                // SAFETY: tests `IOleWindow::GetWindow` during `OnFileOk`.
                let hwnd = unsafe { ole.GetWindow() }?;
                // SAFETY: reads `GetResult` inside `OnFileOk`.
                let item = unsafe { d.GetResult() }?;
                // SAFETY: reads display name.
                let raw = unsafe { item.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING) }?;
                // SAFETY: converts PWSTR to String.
                let path = unsafe { raw.to_string() }?;
                // SAFETY: frees shell-allocated display name.
                unsafe { CoTaskMemFree(Some(raw.0.cast::<c_void>())) };
                *self.got.borrow_mut() = Some((hwnd.0 as isize, path));
                Ok(())
            }
            fn OnFolderChanging(&self, _: Ref<IFileDialog>, _: Ref<IShellItem>) -> Result<()> {
                Ok(())
            }
            fn OnFolderChange(&self, _: Ref<IFileDialog>) -> Result<()> {
                Ok(())
            }
            fn OnSelectionChange(&self, _: Ref<IFileDialog>) -> Result<()> {
                Ok(())
            }
            fn OnShareViolation(
                &self,
                _: Ref<IFileDialog>,
                _: Ref<IShellItem>,
            ) -> Result<FDE_SHAREVIOLATION_RESPONSE> {
                Ok(FDESVR_DEFAULT)
            }
            fn OnTypeChange(&self, _: Ref<IFileDialog>) -> Result<()> {
                Ok(())
            }
            fn OnOverwrite(
                &self,
                _: Ref<IFileDialog>,
                _: Ref<IShellItem>,
            ) -> Result<FDE_OVERWRITE_RESPONSE> {
                Ok(FDEOR_DEFAULT)
            }
        }

        #[test]
        fn wpf_like_sink_reads_window_and_result_in_on_file_ok() {
            // SAFETY: initializes STA COM for this test thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let dialog: IFileSaveDialog = Dialog::new(true).unwrap().into();
            let got = Rc::new(RefCell::new(None));
            let sink: IFileDialogEvents = WpfLike {
                got: Rc::clone(&got),
            }
            .into();
            // SAFETY: advises test sink.
            let _ = unsafe { dialog.Advise(&sink) }.unwrap();
            // SAFETY: sets initial file name.
            unsafe { dialog.SetFileName(w!("default.mp4")) }.unwrap();
            let (_tmp, dir) = canonical_tempdir();
            let picked = dir
                .join("arke-dialog-wpf-test.mp4")
                .to_string_lossy()
                .into_owned();
            CANNED.with(|c| {
                *c.borrow_mut() = Some(crate::proto::Response {
                    ok: true,
                    paths: vec![picked.clone()],
                    filter_index: 1,
                    windows: false,
                    control_values: Vec::new(),
                });
            });
            // SAFETY: shows with canned response.
            unsafe { dialog.Show(None) }.unwrap();
            let (_, path) = got.borrow().clone().expect("OnFileOk ran");
            assert_eq!(path, picked);
        }

        #[implement(IFileDialogEvents)]
        struct QtLike {
            folder: Rc<RefCell<Option<String>>>,
            at_ok: Rc<RefCell<Option<String>>>,
        }

        impl IFileDialogEvents_Impl for QtLike_Impl {
            fn OnFileOk(&self, _: Ref<IFileDialog>) -> Result<()> {
                *self.at_ok.borrow_mut() = self.folder.borrow().clone();
                Ok(())
            }
            fn OnFolderChanging(&self, _: Ref<IFileDialog>, folder: Ref<IShellItem>) -> Result<()> {
                let item = folder.ok()?;
                // SAFETY: reads folder path from `OnFolderChanging`.
                let raw = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }?;
                // SAFETY: converts PWSTR to String.
                let path = unsafe { raw.to_string() }?;
                // SAFETY: frees shell-allocated string.
                unsafe { CoTaskMemFree(Some(raw.0.cast::<c_void>())) };
                *self.folder.borrow_mut() = Some(path);
                Ok(())
            }
            fn OnFolderChange(&self, _: Ref<IFileDialog>) -> Result<()> {
                Ok(())
            }
            fn OnSelectionChange(&self, _: Ref<IFileDialog>) -> Result<()> {
                Ok(())
            }
            fn OnShareViolation(
                &self,
                _: Ref<IFileDialog>,
                _: Ref<IShellItem>,
            ) -> Result<FDE_SHAREVIOLATION_RESPONSE> {
                Ok(FDESVR_DEFAULT)
            }
            fn OnTypeChange(&self, _: Ref<IFileDialog>) -> Result<()> {
                Ok(())
            }
            fn OnOverwrite(
                &self,
                _: Ref<IFileDialog>,
                _: Ref<IShellItem>,
            ) -> Result<FDE_OVERWRITE_RESPONSE> {
                Ok(FDEOR_DEFAULT)
            }
        }

        #[test]
        fn qt_like_sink_receives_folder_changing_before_on_file_ok() {
            // SAFETY: initializes STA COM for this test thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let (_tmp, dir) = canonical_tempdir();
            let dir_s = dir.to_string_lossy().into_owned();
            for folder_picker in [true, false] {
                let dialog: IFileOpenDialog = Dialog::new(false).unwrap().into();
                let folder = Rc::new(RefCell::new(None));
                let at_ok = Rc::new(RefCell::new(None));
                let sink: IFileDialogEvents = QtLike {
                    folder: Rc::clone(&folder),
                    at_ok: Rc::clone(&at_ok),
                }
                .into();
                // SAFETY: advises test sink.
                let _ = unsafe { dialog.Advise(&sink) }.unwrap();
                if folder_picker {
                    // SAFETY: enables folder picker mode.
                    unsafe { dialog.SetOptions(FOS_PICKFOLDERS) }.unwrap();
                }
                let picked = if folder_picker {
                    dir_s.clone()
                } else {
                    dir.join("sample.txt").to_string_lossy().into_owned()
                };
                CANNED.with(|c| {
                    *c.borrow_mut() = Some(crate::proto::Response {
                        ok: true,
                        paths: vec![picked],
                        filter_index: 1,
                        windows: false,
                        control_values: Vec::new(),
                    });
                });
                // SAFETY: shows with canned response.
                unsafe { dialog.Show(None) }.unwrap();
                assert_eq!(at_ok.borrow().as_deref(), Some(dir_s.as_str()));
            }
        }

        #[test]
        fn request_splits_absolute_file_name() {
            // SAFETY: initializes STA COM for this test thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let dialog = Dialog::new(true).unwrap();
            dialog.st.borrow_mut().file_name = r"C:\Projects\Demo\doc.txt".into();
            let req = dialog.request(HWND::default());
            assert_eq!(req.folder.as_deref(), Some(r"C:\Projects\Demo"));
            assert_eq!(req.file_name, "doc.txt");
            assert_eq!(req.folder_from_app, Some(true));
        }

        #[test]
        fn push_button_does_not_force_windows_fallback() {
            // SAFETY: initializes STA COM for this test thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let dialog: IFileOpenDialog = Dialog::new(false).unwrap().into();
            let custom: IFileDialogCustomize = dialog.cast().unwrap();
            // SAFETY: simulates Microsoft Edge adding "Upload from mobile".
            unsafe { custom.StartVisualGroup(100, w!("")) }.unwrap();
            // SAFETY: adds an optional secondary push button.
            unsafe { custom.AddPushButton(101, w!("Upload from mobile")) }.unwrap();
            // SAFETY: closes the visual group.
            unsafe { custom.EndVisualGroup() }.unwrap();

            let (_tmp, dir) = canonical_tempdir();
            let picked = dir
                .join("arke-dialog-edge-btn.txt")
                .to_string_lossy()
                .into_owned();
            CANNED.with(|c| {
                *c.borrow_mut() = Some(crate::proto::Response {
                    ok: true,
                    paths: vec![picked.clone()],
                    filter_index: 1,
                    windows: false,
                    control_values: Vec::new(),
                });
            });
            // SAFETY: shows with canned Arke response (proves it did NOT fall back to Windows).
            unsafe { dialog.Show(None) }.unwrap();
            // SAFETY: reads the picked result back.
            let item = unsafe { dialog.GetResult() }.unwrap();
            assert_eq!(item_path(&item).as_deref(), Some(picked.as_str()));
        }

        #[test]
        fn combo_box_and_check_button_round_trip_through_picker() {
            // SAFETY: initializes STA COM for this test thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let dialog: IFileSaveDialog = Dialog::new(true).unwrap().into();
            let custom: IFileDialogCustomize = dialog.cast().unwrap();
            // SAFETY: simulates Notepad adding an Encoding combo box and a checkbox.
            unsafe { custom.StartVisualGroup(10, w!("&Encoding:")) }.unwrap();
            // SAFETY: adds the combo box inside the labeled visual group.
            unsafe { custom.AddComboBox(11) }.unwrap();
            // SAFETY: adds UTF-8 option.
            unsafe { custom.AddControlItem(11, 1, w!("UTF-8")) }.unwrap();
            // SAFETY: adds UTF-16 LE option.
            unsafe { custom.AddControlItem(11, 2, w!("UTF-16 LE")) }.unwrap();
            // SAFETY: selects UTF-8 initially.
            unsafe { custom.SetSelectedControlItem(11, 1) }.unwrap();
            // SAFETY: closes the visual group.
            unsafe { custom.EndVisualGroup() }.unwrap();
            // SAFETY: adds a checkbox initially unchecked.
            unsafe { custom.AddCheckButton(20, w!("&Read-only"), false) }.unwrap();

            let (_tmp, dir) = canonical_tempdir();
            let picked = dir
                .join("arke-dialog-notepad.txt")
                .to_string_lossy()
                .into_owned();
            CANNED.with(|c| {
                *c.borrow_mut() = Some(crate::proto::Response {
                    ok: true,
                    paths: vec![picked],
                    filter_index: 1,
                    windows: false,
                    control_values: vec![(11, CustomValue::Int(2)), (20, CustomValue::Int(1))],
                });
            });
            // SAFETY: shows with canned Arke response changing both controls.
            unsafe { dialog.Show(None) }.unwrap();
            // SAFETY: verifies the new combo selection was written back.
            let sel = unsafe { custom.GetSelectedControlItem(11) }.unwrap();
            assert_eq!(sel, 2);
            // SAFETY: verifies the new checkbox state was written back.
            let checked = unsafe { custom.GetCheckButtonState(20) }.unwrap();
            assert!(checked.as_bool());
        }

        #[test]
        fn edit_box_and_open_dropdown_round_trip_through_picker() {
            // SAFETY: initializes STA COM for this test thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let dialog: IFileOpenDialog = Dialog::new(false).unwrap().into();
            let custom: IFileDialogCustomize = dialog.cast().unwrap();
            // SAFETY: enables split Open button dropdown.
            unsafe { custom.EnableOpenDropDown(40) }.unwrap();
            // SAFETY: adds Open dropdown items.
            unsafe { custom.AddControlItem(40, 1, w!("Open")) }.unwrap();
            // SAFETY: adds secondary Open action.
            unsafe { custom.AddControlItem(40, 2, w!("Open Read-Only")) }.unwrap();
            // SAFETY: adds a labeled EditBox (like CorelDRAW's "Notes:").
            unsafe { custom.StartVisualGroup(30, w!("Notes:")) }.unwrap();
            // SAFETY: adds the EditBox.
            unsafe { custom.AddEditBox(31, w!("initial")) }.unwrap();
            // SAFETY: closes the visual group.
            unsafe { custom.EndVisualGroup() }.unwrap();

            let (_tmp, dir) = canonical_tempdir();
            let picked = dir
                .join("arke-dialog-edit-open.cdr")
                .to_string_lossy()
                .into_owned();
            CANNED.with(|c| {
                *c.borrow_mut() = Some(crate::proto::Response {
                    ok: true,
                    paths: vec![picked],
                    filter_index: 1,
                    windows: false,
                    control_values: vec![
                        (40, CustomValue::Int(2)),
                        (31, CustomValue::Text("client rev 3".into())),
                    ],
                });
            });
            // SAFETY: shows with canned Arke response updating both EditBox and OpenDropDown.
            unsafe { dialog.Show(None) }.unwrap();
            let req = LAST_REQUEST.with(|slot| slot.borrow_mut().take()).unwrap();
            assert!(req.controls.iter().any(|c| c.id == 40
                && matches!(c.kind, CustomControlKind::OpenDropDown { .. })));
            assert!(req.controls.iter().any(|c| c.id == 31
                && c.label == "Notes:"
                && matches!(&c.kind, CustomControlKind::Edit { text } if text == "initial")));
            // SAFETY: verifies OpenDropDown selection was written back.
            assert_eq!(unsafe { custom.GetSelectedControlItem(40) }.unwrap(), 2);
            // SAFETY: verifies EditBox text was written back.
            let txt = unsafe { custom.GetEditBoxText(31) }.unwrap();
            assert!(!txt.is_null());
            // SAFETY: converts returned PWSTR to String.
            let got = unsafe { PWSTR(txt).to_string() }.unwrap();
            // SAFETY: frees CoTaskMemAlloc string returned by GetEditBoxText.
            unsafe { CoTaskMemFree(Some(txt.cast::<c_void>())) };
            assert_eq!(got, "client rev 3");
        }

        #[implement(IFileDialogEvents, IFileDialogControlEvents)]
        struct CorelLike {
            toggled: Rc<RefCell<Vec<(u32, bool)>>>,
        }

        impl IFileDialogEvents_Impl for CorelLike_Impl {
            fn OnFileOk(&self, _: Ref<IFileDialog>) -> Result<()> {
                Ok(())
            }
            fn OnFolderChanging(&self, _: Ref<IFileDialog>, _: Ref<IShellItem>) -> Result<()> {
                Ok(())
            }
            fn OnFolderChange(&self, _: Ref<IFileDialog>) -> Result<()> {
                Ok(())
            }
            fn OnSelectionChange(&self, _: Ref<IFileDialog>) -> Result<()> {
                Ok(())
            }
            fn OnShareViolation(
                &self,
                _: Ref<IFileDialog>,
                _: Ref<IShellItem>,
            ) -> Result<FDE_SHAREVIOLATION_RESPONSE> {
                Ok(FDESVR_DEFAULT)
            }
            fn OnTypeChange(&self, pfd: Ref<IFileDialog>) -> Result<()> {
                let d = pfd.ok()?;
                let custom: IFileDialogCustomize = d.cast()?;
                // SAFETY: queries active filter index inside `OnTypeChange`.
                let ix = unsafe { d.GetFileTypeIndex() }?;
                let show_psd = ix == 1;
                let psd_state = if show_psd {
                    CDCS_VISIBLE | CDCS_ENABLED
                } else {
                    CDCS_INACTIVE
                };
                let cdr_state = if show_psd {
                    CDCS_INACTIVE
                } else {
                    CDCS_VISIBLE | CDCS_ENABLED
                };
                // SAFETY: toggles format-dependent control groups just like CorelDRAW Export.
                unsafe { custom.SetControlState(100, psd_state) }?;
                // SAFETY: toggles Notes group.
                unsafe { custom.SetControlState(200, cdr_state) }?;
                if show_psd {
                    // SAFETY: clears any previous item and populates Compression type combo for PSD.
                    let _ = unsafe { custom.RemoveControlItem(101, 1) };
                    // SAFETY: adds RLE item.
                    unsafe { custom.AddControlItem(101, 1, w!("RLE Compression")) }?;
                    // SAFETY: selects RLE item.
                    unsafe { custom.SetSelectedControlItem(101, 1) }?;
                } else {
                    // SAFETY: populates Notes edit box for CDR.
                    unsafe { custom.SetEditBoxText(201, w!("CDR note")) }?;
                }
                Ok(())
            }
            fn OnOverwrite(
                &self,
                _: Ref<IFileDialog>,
                _: Ref<IShellItem>,
            ) -> Result<FDE_OVERWRITE_RESPONSE> {
                Ok(FDEOR_DEFAULT)
            }
        }

        impl IFileDialogControlEvents_Impl for CorelLike_Impl {
            fn OnItemSelected(&self, _: Ref<IFileDialogCustomize>, _: u32, _: u32) -> Result<()> {
                Ok(())
            }
            fn OnButtonClicked(&self, _: Ref<IFileDialogCustomize>, _: u32) -> Result<()> {
                Ok(())
            }
            fn OnCheckButtonToggled(
                &self,
                _: Ref<IFileDialogCustomize>,
                id: u32,
                checked: WBOOL,
            ) -> Result<()> {
                self.toggled.borrow_mut().push((id, checked.as_bool()));
                Ok(())
            }
            fn OnControlActivating(&self, _: Ref<IFileDialogCustomize>, _: u32) -> Result<()> {
                Ok(())
            }
        }

        #[test]
        fn on_type_change_dynamically_updates_visible_controls() {
            // SAFETY: initializes STA COM for this test thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let dialog: IFileSaveDialog = Dialog::new(true).unwrap().into();
            let custom: IFileDialogCustomize = dialog.cast().unwrap();
            let specs = [
                COMDLG_FILTERSPEC {
                    pszName: w!("PSD - Adobe Photoshop"),
                    pszSpec: w!("*.psd"),
                },
                COMDLG_FILTERSPEC {
                    pszName: w!("CDR - CorelDRAW"),
                    pszSpec: w!("*.cdr"),
                },
            ];
            // SAFETY: registers two export formats.
            unsafe { dialog.SetFileTypes(&specs) }.unwrap();
            // SAFETY: selects PSD initially.
            unsafe { dialog.SetFileTypeIndex(1) }.unwrap();
            // SAFETY: registers shared checkbox + PSD-only combo + CDR-only edit box.
            unsafe { custom.AddCheckButton(10, w!("Selected only"), true) }.unwrap();
            // SAFETY: registers Compression visual group + combo.
            unsafe { custom.StartVisualGroup(100, w!("Compression type")) }.unwrap();
            // SAFETY: registers Compression combo.
            unsafe { custom.AddComboBox(101) }.unwrap();
            // SAFETY: ends Compression visual group.
            unsafe { custom.EndVisualGroup() }.unwrap();
            // SAFETY: registers Notes visual group + edit box.
            unsafe { custom.StartVisualGroup(200, w!("Notes:")) }.unwrap();
            // SAFETY: registers Notes edit box.
            unsafe { custom.AddEditBox(201, w!("")) }.unwrap();
            // SAFETY: ends Notes visual group.
            unsafe { custom.EndVisualGroup() }.unwrap();

            let toggled = Rc::new(RefCell::new(Vec::new()));
            let sink: IFileDialogEvents = CorelLike {
                toggled: Rc::clone(&toggled),
            }
            .into();
            // SAFETY: advises CorelDRAW-like sink.
            let _ = unsafe { dialog.Advise(&sink) }.unwrap();

            let (_tmp, dir) = canonical_tempdir();
            let picked = dir
                .join("arke-dialog-corel.cdr")
                .to_string_lossy()
                .into_owned();
            SYNC_LOG.with(|log| log.borrow_mut().clear());
            LIVE_EVENTS.with(|q| {
                *q.borrow_mut() = vec![
                    ClientMsg::TypeChanged { filter_index: 2 },
                    ClientMsg::ControlChanged {
                        id: 10,
                        value: CustomValue::Int(0),
                    },
                ];
            });
            CANNED.with(|c| {
                *c.borrow_mut() = Some(crate::proto::Response {
                    ok: true,
                    paths: vec![picked],
                    filter_index: 2,
                    windows: false,
                    control_values: vec![
                        (10, CustomValue::Int(0)),
                        (201, CustomValue::Text("final note".into())),
                    ],
                });
            });
            // SAFETY: shows with scripted live TypeChanged + ControlChanged events.
            unsafe { dialog.Show(None) }.unwrap();

            // Initial request reflected PSD only (Compression visible, Notes hidden).
            let req = LAST_REQUEST.with(|slot| slot.borrow_mut().take()).unwrap();
            let init_ids: Vec<u32> = req.controls.iter().map(|c| c.id).collect();
            assert_eq!(init_ids, vec![10, 101]);

            // Live TypeChanged(2) swapped to CDR (Compression hidden, Notes visible with "CDR note").
            let syncs = SYNC_LOG.with(|log| std::mem::take(&mut *log.borrow_mut()));
            assert_eq!(syncs.len(), 2);
            let cdr_ids: Vec<u32> = syncs[0].controls.iter().map(|c| c.id).collect();
            assert_eq!(cdr_ids, vec![10, 201]);
            assert!(matches!(
                &syncs[0].controls[1].kind,
                CustomControlKind::Edit { text } if text == "CDR note"
            ));
            // Live ControlChanged fired OnCheckButtonToggled once (and Finish did not double-fire).
            assert_eq!(*toggled.borrow(), vec![(10, false)]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::env_bypass_enabled;

    #[test]
    fn env_bypass_accepts_truthy_values_only() {
        assert!(env_bypass_enabled(Some("1")));
        assert!(env_bypass_enabled(Some(" true ")));
        assert!(env_bypass_enabled(Some("YES")));
        assert!(env_bypass_enabled(Some("On")));
        assert!(!env_bypass_enabled(None));
        assert!(!env_bypass_enabled(Some("")));
        assert!(!env_bypass_enabled(Some("0")));
        assert!(!env_bypass_enabled(Some("false")));
    }
}
