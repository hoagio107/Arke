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

use super::{BatchRename, MoveToNewFolderAction, OpFollowUp};
use crate::explorer::{Explorer, ExplorerEvent, spawn_thread};
use crate::shell::FileOp;

/// Kind of suspicious filename disguise detected on a single file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpoofWarning {
    /// Filename contains a Unicode BiDi / Right-to-Left Override control (`\u{202E}`, etc.).
    BidiOverride,
    /// Executable/script extension disguised behind a document/image/archive extension
    /// (e.g. `invoice.pdf.exe`).
    DoubleExtension {
        /// Apparent decoy extension shown to the user (lowercase, without dot).
        decoy: &'static str,
        /// Actual executable extension Windows will launch (lowercase, without dot).
        actual: &'static str,
    },
}

const EXEC_EXTS: &[&str] = &[
    "exe", "scr", "com", "bat", "cmd", "vbs", "vbe", "js", "jse", "wsf", "wsh", "ps1", "msi",
    "msp", "hta", "pif", "cpl", "lnk",
];

const DECOY_EXTS: &[&str] = &[
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "rtf", "csv", "odt", "ods", "jpg",
    "jpeg", "png", "gif", "webp", "bmp", "tif", "tiff", "svg", "mp3", "wav", "mp4", "avi", "mov",
    "mkv", "zip", "rar", "7z", "psd", "ai", "cdr",
];

/// Detects filenames attempting to masquerade as harmless documents (Unicode RTLO/BiDi control
/// characters or `<doc>.<exec>` double extensions such as `invoice.pdf.exe`).
#[must_use]
pub(crate) fn spoofed_executable_warning(name: &str) -> Option<SpoofWarning> {
    if name
        .chars()
        .any(|c| matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
    {
        return Some(SpoofWarning::BidiOverride);
    }
    let (rest, raw_actual) = name.rsplit_once('.')?;
    let actual = EXEC_EXTS
        .iter()
        .copied()
        .find(|ext| ext.eq_ignore_ascii_case(raw_actual))?;
    let (before_decoy, raw_decoy) = rest.rsplit_once('.')?;
    if before_decoy.trim().is_empty() {
        return None;
    }
    let decoy = DECOY_EXTS
        .iter()
        .copied()
        .find(|ext| ext.eq_ignore_ascii_case(raw_decoy))?;
    Some(SpoofWarning::DoubleExtension { decoy, actual })
}

/// Computes a clean folder name from the longest common prefix shared by 2+ selected item names
/// (e.g. `["Banner_v1.psd", "Banner_v2.psd"]` -> `Some("Banner")`). Returns `None` when fewer
/// than 2 names share a meaningful valid prefix.
#[must_use]
pub(crate) fn common_folder_name(names: &[&str]) -> Option<String> {
    fn stem(n: &str) -> &str {
        match n.rsplit_once('.') {
            Some((s, ext)) if !s.is_empty() && !ext.is_empty() && ext.len() <= 10 => s,
            _ => n,
        }
    }
    if names.len() < 2 {
        return None;
    }
    let stems: Vec<Vec<char>> = names.iter().map(|n| stem(n).chars().collect()).collect();
    let first = stems.first()?;
    let mut prefix_len = first.len();
    for other in &stems[1..] {
        prefix_len = prefix_len.min(other.len());
        let mut matched = 0;
        while matched < prefix_len && first[matched].eq_ignore_ascii_case(&other[matched]) {
            matched += 1;
        }
        prefix_len = matched;
        if prefix_len < 2 {
            return None;
        }
    }
    let cut_mid_word = stems
        .iter()
        .any(|s| s.get(prefix_len).is_some_and(|c| c.is_alphanumeric()))
        && first[prefix_len - 1].is_alphanumeric();
    let end = if cut_mid_word {
        first[..prefix_len]
            .iter()
            .rposition(|c| matches!(c, ' ' | '_' | '-' | '.' | '(' | '[' | ',' | ';'))
            .filter(|&pos| pos >= 2)
            .unwrap_or(prefix_len)
    } else {
        prefix_len
    };
    let raw: String = first[..end].iter().collect();
    let cleaned = raw
        .trim()
        .trim_end_matches([' ', '_', '-', '.', '(', '[', ',', ';'])
        .trim();
    if cleaned.chars().count() < 2 {
        return None;
    }
    arke_core::path::validate_file_name(cleaned).ok()?;
    Some(cleaned.to_owned())
}

/// Encodes an RGBA image into a 32-bit bottom-up Windows `CF_DIB` (`BITMAPINFOHEADER` + BGRA
/// pixels) ready for `SetClipboardData(CF_DIB, ...)`.
fn rgba_to_dib(rgba: &image::RgbaImage) -> Vec<u8> {
    let (w, h) = rgba.dimensions();
    let pixel_bytes = (w as usize).saturating_mul(h as usize).saturating_mul(4);
    let mut out = Vec::with_capacity(40 + pixel_bytes);
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&w.cast_signed().to_le_bytes()); // biWidth
    out.extend_from_slice(&h.cast_signed().to_le_bytes()); // biHeight (>0 = bottom-up)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes()); // biSizeImage
    out.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant
    for y in (0..h).rev() {
        for x in 0..w {
            let [r, g, b, a] = rgba.get_pixel(x, y).0;
            out.extend_from_slice(&[b, g, r, a]);
        }
    }
    out
}

/// Decodes a local image file (capped at 64 MiB / 16384px) and writes both PNG and `CF_DIB`
/// formats onto the system clipboard.
fn copy_image_file_blocking(path: &Path) -> Result<(), String> {
    const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > MAX_FILE_BYTES {
        return Err(t!("copy_image.too_large").into_owned());
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|e| e.to_string())?;
    let rgba = decoded.to_rgba8();
    let png = arke_core::thumbs::to_png(&rgba).map_err(|e| e.to_string())?;
    let dib = rgba_to_dib(&rgba);
    crate::platform::sys::set_clipboard_image(&png, &dib)
}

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
    /// F7 action: moves the current selection into a new folder (named by common prefix when found).
    pub(in crate::explorer) fn move_to_new_folder_action(
        &mut self,
        _: &MoveToNewFolderAction,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.picker_mode.is_active() {
            self.move_into_new_folder(cx);
        }
    }

    /// "Move contents out" (unwrap folder): moves every direct child of `folder` into its parent
    /// directory and removes the emptied folder (with full Ctrl+Z undo via `follow.merged`).
    pub(crate) fn unwrap_folder(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        if self.search.mode || self.picker_mode.is_active() || arke_core::site::off_disk(&folder) {
            return;
        }
        let Some(parent) = folder.parent().map(Path::to_path_buf) else {
            return;
        };
        let folder_scan = folder.clone();
        let (tx, rx) = flume::bounded::<Result<Vec<PathBuf>, String>>(1);
        spawn_thread("unwrap-scan", move || {
            let res = std::fs::read_dir(&folder_scan)
                .map_err(|e| e.to_string())
                .map(|entries| {
                    entries
                        .filter_map(Result::ok)
                        .map(|e| e.path())
                        .collect::<Vec<_>>()
                });
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.recv_async().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| match result {
                Ok(sources) if sources.is_empty() => {
                    this.notice.text = Some(t!("unwrap_folder.empty").into_owned());
                    cx.notify();
                }
                Ok(sources) => {
                    let select: Vec<Arc<str>> = sources
                        .iter()
                        .filter_map(|p| p.file_name())
                        .map(|n| Arc::from(n.to_string_lossy().as_ref()))
                        .collect();
                    let follow = OpFollowUp {
                        dest: Some(parent.clone()),
                        select,
                        merged: Some(folder),
                        ..OpFollowUp::default()
                    };
                    this.run_op(
                        FileOp::Move {
                            sources,
                            dest: parent,
                        },
                        follow,
                        cx,
                    );
                }
                Err(error) => {
                    this.notice.text = Some(t!("unwrap_folder.failed", error = error).into_owned());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Decodes an image file off the UI thread and copies its pixels (PNG + CF_DIB) to clipboard.
    pub(crate) fn copy_image_to_clipboard(path: PathBuf, cx: &mut Context<Self>) {
        let (tx, rx) = flume::bounded(1);
        spawn_thread("copy-image", move || {
            let _ = tx.send(copy_image_file_blocking(&path));
        });
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.recv_async().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) => {
                    this.notice.text = Some(t!("copy_image.done").into_owned());
                    cx.notify();
                }
                Err(error) => {
                    this.notice.text = Some(t!("copy_image.failed", error = error).into_owned());
                    cx.notify();
                }
            });
        })
        .detach();
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_folder_name_extracts_clean_shared_prefix() {
        assert_eq!(
            common_folder_name(&["Banner_v1.psd", "Banner_v2.psd"]).as_deref(),
            Some("Banner")
        );
        assert_eq!(
            common_folder_name(&["2026-12 Report A.pdf", "2026-12 Report B.pdf"]).as_deref(),
            Some("2026-12 Report")
        );
        // Single item or unrelated names return None (caller falls back to default "New folder").
        assert_eq!(common_folder_name(&["only_one.txt"]), None);
        assert_eq!(common_folder_name(&["alpha.png", "beta.png"]), None);
        // Multibyte UTF-8 prefix is handled on char boundaries without panic.
        assert_eq!(
            common_folder_name(&["Thiết kế_01.cdr", "Thiết kế_02.cdr"]).as_deref(),
            Some("Thiết kế")
        );
    }

    #[test]
    fn spoofed_executable_warning_flags_double_extensions_and_rtlo() {
        assert_eq!(
            spoofed_executable_warning("invoice.pdf.exe"),
            Some(SpoofWarning::DoubleExtension {
                decoy: "pdf",
                actual: "exe",
            })
        );
        assert_eq!(
            spoofed_executable_warning("Photo.JPG.SCR"),
            Some(SpoofWarning::DoubleExtension {
                decoy: "jpg",
                actual: "scr",
            })
        );
        assert_eq!(
            spoofed_executable_warning("report\u{202E}fdp.exe"),
            Some(SpoofWarning::BidiOverride)
        );
        // Benign multi-dot filenames must not trigger false alarms.
        assert_eq!(spoofed_executable_warning("archive.tar.gz"), None);
        assert_eq!(spoofed_executable_warning("bundle.min.js"), None);
        assert_eq!(spoofed_executable_warning("report.v2.pdf"), None);
        assert_eq!(spoofed_executable_warning("setup.x64.exe"), None);
    }

    #[test]
    fn rgba_to_dib_produces_valid_bottom_up_32bit_bitmap() {
        let mut img = image::RgbaImage::new(2, 2);
        img.put_pixel(0, 0, image::Rgba([255, 0, 0, 255])); // top-left = red
        img.put_pixel(0, 1, image::Rgba([0, 0, 255, 128])); // bottom-left = blue
        let dib = rgba_to_dib(&img);
        assert_eq!(dib.len(), 40 + 2 * 2 * 4);
        assert_eq!(u32::from_le_bytes(dib[0..4].try_into().unwrap()), 40);
        // Bottom row (y=1) is stored first in bottom-up DIB as BGRA: blue = [255, 0, 0, 128].
        assert_eq!(&dib[40..44], &[255, 0, 0, 128]);
        // Top row (y=0) is stored second: red = [0, 0, 255, 255].
        assert_eq!(&dib[48..52], &[0, 0, 255, 255]);
    }
}
