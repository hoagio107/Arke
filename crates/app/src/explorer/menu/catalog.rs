// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Fork satellite module for Explorer context menu: Edit note, Add to collection, Batch rename,
//! Check locking apps, Disk usage, and Find duplicates entries & command dispatch.

use std::path::{Path, PathBuf};

use gpui::{App, Context};

use super::access::own_access;
use super::{MenuCommand, MenuEntry, item, lab};
use crate::assets::Icon;
use crate::explorer::{Explorer, ExplorerEvent};

fn prepend_spoof_warning(entries: &mut Vec<MenuEntry>, targets: &[(PathBuf, bool)]) {
    let [(path, false)] = targets else {
        return;
    };
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let Some(warning) = crate::explorer::ops::fork::spoofed_executable_warning(name) else {
        return;
    };
    let label = match warning {
        crate::explorer::ops::fork::SpoofWarning::BidiOverride => {
            t!("menu.spoof_bidi_warning").into_owned()
        }
        crate::explorer::ops::fork::SpoofWarning::DoubleExtension { decoy, actual } => t!(
            "menu.spoof_ext_warning",
            actual = format!(".{actual}"),
            decoy = format!(".{decoy}")
        )
        .into_owned(),
    };
    entries.splice(
        0..0,
        [
            super::plain(label.into(), None, MenuCommand::SpoofWarning, false),
            MenuEntry::Separator,
        ],
    );
}

fn push_single_target_items(
    extra: &mut Vec<MenuEntry>,
    targets: &[(PathBuf, bool)],
    search_mode: bool,
) {
    use MenuCommand as C;
    let [(path, is_dir)] = targets else {
        return;
    };
    let on_disk = !arke_core::site::off_disk(path);
    if *is_dir && !search_mode && on_disk && path.parent().is_some() {
        extra.push(item(
            lab("unwrap_folder", t!("unwrap_folder.menu")),
            None,
            C::UnwrapFolder,
        ));
    }
    if !*is_dir
        && on_disk
        && path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "tif" | "tiff" | "ico"
            )
        })
    {
        extra.push(item(
            lab("copy_image", t!("copy_image.menu")),
            None,
            C::CopyImage,
        ));
    }
    extra.push(item(
        lab("catalog_note", t!("catalog.edit_note")),
        None,
        C::EditNote,
    ));
    if on_disk {
        extra.push(item(
            lab("check_locks", t!("locks.menu")),
            None,
            C::CheckLocks,
        ));
    }
}

/// Adds Edit note, Add to collection, Batch rename, Check locks, Disk usage, and Find duplicates
/// entries to the Explorer context menu (skipped in Open/Save picker windows) without perturbing
/// upstream menu ordering. Official Tags are provided by `explorer/menu/tags.rs`.
pub(super) fn add_catalog_items(
    entries: &mut Vec<MenuEntry>,
    targets: &[(PathBuf, bool)],
    current_dir: Option<&Path>,
    picker_active: bool,
    search_mode: bool,
    cx: &App,
) {
    use MenuCommand as C;
    use arke_catalog::store::CollectionKind;

    if picker_active {
        return;
    }

    prepend_spoof_warning(entries, targets);

    let mut extra = Vec::new();
    let cat_store = crate::catalog_store::CatalogStore::try_global(cx);
    let paths: Vec<PathBuf> = targets.iter().map(|(p, _)| p.clone()).collect();

    if !paths.is_empty() {
        if !search_mode {
            extra.push(item(
                lab("batch_rename", t!("batch_rename.menu")),
                Some("Shift+F2"),
                C::BatchRename,
            ));
        }
        push_single_target_items(&mut extra, targets, search_mode);

        let mut col_children: Vec<MenuEntry> = Vec::new();
        if let Some(store) = &cat_store {
            let cat = store.read(cx);
            for col in cat.collections() {
                if matches!(col.kind, CollectionKind::Manual { .. }) {
                    col_children.push(item(col.name.clone(), None, C::AddToCollection(col.id)));
                }
            }
            if !col_children.is_empty() {
                col_children.push(MenuEntry::Separator);
            }
        }
        col_children.push(item(t!("catalog.new_collection"), None, C::NewCollection));
        let col_label = t!("catalog.add_to_collection");
        let col_access = own_access("catalog_collection", &col_label, None);
        extra.push(MenuEntry::Submenu {
            label: col_label.into(),
            access: col_access,
            enabled: true,
            icon: None,
            glyph: Some(Icon::Shelf),
            children: col_children,
            shell: false,
            lazy: None,
            key: None,
            pin: None,
        });
    }

    let dup_folder = match targets {
        [(path, true)] => Some(path.as_path()),
        [] => current_dir,
        _ => None,
    };
    if dup_folder.is_some_and(|p| !arke_core::site::off_disk(p)) {
        extra.push(item(
            lab("catalog_dups", t!("dedup.find_here")),
            None,
            C::FindDuplicates,
        ));
        extra.push(item(
            lab("disk_usage", t!("disk_usage.analyze_here")),
            None,
            C::AnalyzeDiskUsage,
        ));
    }

    if extra.is_empty() {
        return;
    }
    let at = entries
        .iter()
        .position(|e| matches!(e, MenuEntry::Item(it) if it.command == C::Properties))
        .unwrap_or(entries.len());
    entries.splice(at..at, extra);
}

impl Explorer {
    /// Executes a catalog-related context menu command (`EditNote`, `AddToCollection`,
    /// `NewCollection`, `FindDuplicates`, `AnalyzeDiskUsage`, `CheckLocks`).
    pub(super) fn run_catalog_command(
        &mut self,
        cmd: MenuCommand,
        targets: Vec<(PathBuf, bool)>,
        cx: &mut Context<Self>,
    ) {
        use MenuCommand as C;
        match cmd {
            C::EditNote => {
                if let Some((path, _)) = targets.into_iter().next() {
                    cx.emit(ExplorerEvent::OpenNoteDialog { path });
                }
            }
            C::AddToCollection(col_id) => {
                let paths: Vec<PathBuf> = targets.into_iter().map(|(p, _)| p).collect();
                if !paths.is_empty() {
                    let store = crate::catalog_store::CatalogStore::global(cx);
                    let name = store
                        .read(cx)
                        .data()
                        .collection(col_id)
                        .map_or_default(|c| c.name.clone());
                    let added =
                        store.update(cx, |cat, cx| cat.add_to_collection(col_id, &paths, cx));
                    if added > 0 {
                        self.notice.text = Some(
                            t!(
                                "catalog.added_to_collection",
                                count = added,
                                name = name.as_str()
                            )
                            .into_owned(),
                        );
                    }
                }
            }
            C::NewCollection => {
                let paths: Vec<PathBuf> = targets.into_iter().map(|(p, _)| p).collect();
                cx.emit(ExplorerEvent::OpenCollectionDialog { paths });
            }
            C::FindDuplicates => {
                let root = match targets.as_slice() {
                    [(path, true)] => Some(path.clone()),
                    [] => self.current_path().map(PathBuf::from),
                    _ => None,
                };
                if let Some(root) = root {
                    cx.emit(ExplorerEvent::OpenDedupPage { root });
                }
            }
            C::AnalyzeDiskUsage => {
                let root = match targets.as_slice() {
                    [(path, true)] => Some(path.clone()),
                    [] => self.current_path().map(PathBuf::from),
                    _ => None,
                };
                if let Some(root) = root {
                    cx.emit(ExplorerEvent::OpenDiskUsagePage { root });
                }
            }
            C::CheckLocks => {
                if let Some((path, _)) = targets.into_iter().next() {
                    cx.emit(ExplorerEvent::CheckLocks { path });
                }
            }
            C::UnwrapFolder => {
                if let Some((path, true)) = targets.into_iter().next() {
                    self.unwrap_folder(path, cx);
                }
            }
            C::CopyImage => {
                if let Some((path, false)) = targets.into_iter().next() {
                    Self::copy_image_to_clipboard(path, cx);
                }
            }
            _ => {}
        }
    }
}
