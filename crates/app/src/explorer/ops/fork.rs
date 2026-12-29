// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Fork-specific file operations kept beside `explorer/ops.rs`:
//! - PowerRename-style batch rename launcher & executor (`Shift+F2`)
//! - Paste Special as NTFS Hard Link / Junction / Symlink
//! - Virtual disk image mount (`.iso`, `.vhd`, `.vhdx`)

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{Context, Window};

use super::{BatchRename, OpFollowUp};
use crate::explorer::{Explorer, ExplorerEvent, spawn_thread};
use crate::shell::FileOp;

fn format_ymd(time: std::time::SystemTime) -> Option<String> {
    let secs = i64::try_from(time.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs()).ok()?;
    let (y, m, d) = arke_core::time::civil_from_days(secs.div_euclid(86_400));
    Some(format!("{y:04}-{m:02}-{d:02}"))
}

fn create_links_from_clipboard(
    shell: &dyn crate::shell::Shell,
    dest: &Path,
    kind: crate::platform::sys::LinkKind,
) -> Result<usize, String> {
    use crate::platform::sys::{LinkKind, create_hard_link, create_junction, create_symlink};
    let clip = shell
        .clipboard_files()
        .map_err(|e| t!("paste_special.failed", error = e).into_owned())?;
    let Some(clip) = clip else {
        return Err(t!("paste_special.empty_clipboard").into_owned());
    };
    let mut created = 0usize;
    let mut last_err: Option<String> = None;
    for src in clip.0.paths {
        let Ok(meta) = std::fs::metadata(&src) else {
            continue;
        };
        let is_dir = meta.is_dir();
        if kind == LinkKind::HardLink && is_dir {
            last_err = Some(t!("paste_special.hardlink_files_only").into_owned());
            continue;
        }
        if kind == LinkKind::Junction && !is_dir {
            last_err = Some(t!("paste_special.junction_dirs_only").into_owned());
            continue;
        }
        let Some(base_name) = src.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let target_name = if dest.join(base_name).exists() {
            arke_core::path::unique_name(base_name, |n| dest.join(n).exists())
        } else {
            base_name.to_owned()
        };
        let link_path = dest.join(target_name);
        let res = match kind {
            LinkKind::HardLink => create_hard_link(&link_path, &src),
            LinkKind::Junction => create_junction(&link_path, &src),
            LinkKind::Symlink => create_symlink(&link_path, &src, is_dir),
        };
        match res {
            Ok(()) => created += 1,
            Err(err) if kind == LinkKind::Symlink && err.raw_os_error() == Some(1314) => {
                last_err = Some(t!("paste_special.symlink_dev_mode").into_owned());
            }
            Err(err) => {
                last_err = Some(t!("paste_special.failed", error = err).into_owned());
            }
        }
    }
    if created > 0 {
        Ok(created)
    } else {
        Err(last_err.unwrap_or_else(|| t!("paste_special.empty_clipboard").into_owned()))
    }
}

impl Explorer {
    /// Shift+F2 action: opens the batch rename dialog for the selected items.
    pub(in crate::explorer) fn batch_rename_action(
        &mut self,
        _: &BatchRename,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_batch_rename_dialog(cx);
    }

    /// Collects the selected (or cursor) items in the current folder and opens the batch rename modal.
    pub(crate) fn open_batch_rename_dialog(&mut self, cx: &mut Context<Self>) {
        if self.search.mode || self.picker_mode.is_active() {
            return;
        }
        let (Some(model), Some(view)) = (self.model.as_ref(), self.view()) else {
            return;
        };
        let dir = model.path.clone();
        let siblings: Vec<String> = model.entries.iter().map(|e| e.name.to_string()).collect();
        let mut items: Vec<arke_catalog::bulk_rename::RenameItem> = view
            .iter()
            .filter(|e| self.selection.contains(&e.name))
            .filter(|e| arke_core::tree::parent(&e.name).is_none())
            .map(|e| arke_catalog::bulk_rename::RenameItem {
                path: dir.join(&*e.name),
                original: e.name.to_string(),
                is_dir: e.is_dir_like(),
                modified_ymd: e.modified.and_then(format_ymd),
            })
            .collect();
        if items.is_empty()
            && let Some(e) = self.cursor.and_then(|ix| view.get(ix))
            && arke_core::tree::parent(&e.name).is_none()
        {
            items.push(arke_catalog::bulk_rename::RenameItem {
                path: dir.join(&*e.name),
                original: e.name.to_string(),
                is_dir: e.is_dir_like(),
                modified_ymd: e.modified.and_then(format_ymd),
            });
        }
        if items.is_empty() {
            return;
        }
        cx.emit(ExplorerEvent::OpenBatchRename {
            dir,
            items,
            siblings,
        });
    }

    /// Executes a planned batch rename through `FileOp::RenameMany` so Undo (Ctrl+Z) works.
    pub(crate) fn apply_batch_rename(
        &mut self,
        dir: PathBuf,
        items: Vec<(PathBuf, String)>,
        select: Vec<Arc<str>>,
        cx: &mut Context<Self>,
    ) {
        if items.is_empty() {
            return;
        }
        self.selection.select_names(select.clone());
        let follow = OpFollowUp {
            dest: Some(dir),
            select,
            ..OpFollowUp::default()
        };
        self.run_op(FileOp::RenameMany { items }, follow, cx);
    }

    /// Creates hard links, NTFS directory junctions, or symbolic links in `dest` from clipboard files.
    pub(crate) fn paste_as_links(
        &mut self,
        dest: PathBuf,
        kind: crate::platform::sys::LinkKind,
        cx: &mut Context<Self>,
    ) {
        let shell = Arc::clone(&self.services.shell);
        let (tx, rx) = flume::bounded(1);
        spawn_thread("paste-links", move || {
            let result = create_links_from_clipboard(shell.as_ref(), &dest, kind);
            let _ = tx.send(result);
        });
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.recv_async().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| match result {
                Ok(count) => {
                    this.notice.text =
                        Some(t!("paste_special.created", count = count).into_owned());
                    this.reload(cx);
                    cx.notify();
                }
                Err(msg) => {
                    this.notice.text = Some(msg);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Mounts an `.iso`, `.vhd`, or `.vhdx` image off the UI thread and opens the new drive tab.
    pub(crate) fn mount_virtual_disk_file(path: PathBuf, cx: &mut Context<Self>) {
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        let (tx, rx) = flume::bounded(1);
        spawn_thread("mount-vdisk", move || {
            let _ = tx.send(crate::platform::sys::mount_virtual_disk(&path));
        });
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.recv_async().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| match result {
                Ok(Some(drive)) => {
                    crate::workspace::reload_places_everywhere(cx);
                    cx.emit(ExplorerEvent::OpenInNewTab {
                        path: drive,
                        activate: true,
                    });
                }
                Ok(None) => {
                    crate::workspace::reload_places_everywhere(cx);
                    this.notice.text = Some(t!("vdisk.mounted", name = name).into_owned());
                    cx.notify();
                }
                Err(error) => {
                    this.notice.text =
                        Some(t!("vdisk.mount_failed", name = name, error = error).into_owned());
                    cx.notify();
                }
            });
        })
        .detach();
    }
}
