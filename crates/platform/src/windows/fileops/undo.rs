// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Undoing an operation: moving items back where they were, or recycling the items it created.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arke_core::wide;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::UI::Shell::{
    FILEOPERATION_FLAGS, FOF_NOCONFIRMMKDIR, FOF_RENAMEONCOLLISION, FileOperation, IFileOperation,
    IFileOperationProgressSink, IShellItem, SHCreateItemFromParsingName,
};
use windows::core::PCWSTR;

use super::engine::{finish, run};
use super::perform::with_failures;
use super::recorder::Recorder;
use super::recycle_bin::forget_recycled;
use super::{Com, Guard, HIDE_PROGRESS, TopItems, WINDOWS_ASKS, failures, message, shell_item};
use crate::error::PlatformError;
use crate::types::WindowRef;
use crate::types::{FileOp, ItemFailure, OpOutcome, PutBack, Undo};
use crate::windows::fast_recycle::{self, Fit};
use crate::windows::{long_path, shell_notify};

/// Undoes an operation: moves items back, or recycles newly created ones.
pub fn undo(
    undo: &Undo,
    owner: Option<WindowRef>,
    silent: bool,
) -> Result<OpOutcome, PlatformError> {
    undo_with(undo, owner, silent, None)
}

/// Undo with progress shown in Arke instead of Windows' progress window.
pub fn undo_tracked(
    undo: &Undo,
    owner: Option<WindowRef>,
    progress: &std::sync::Arc<crate::types::OpProgress>,
) -> Result<OpOutcome, PlatformError> {
    let recorder: IFileOperationProgressSink = Recorder {
        done: std::cell::RefCell::new(Vec::new()),
        progress: Some(Arc::clone(progress)),
        failed: std::cell::RefCell::new(Vec::new()),
        // Undoing a copy recycles the copies: count those like any recycle.
        top: match undo {
            Undo::Remove(paths) => Some(TopItems::new(paths, &[])),
            Undo::PutBack(_) => None,
        },
        // Putting items back asks nothing (`undo_with`): one whose old name is taken now stays
        // where it is, reported, and nothing there is replaced.
        guard: match undo {
            Undo::PutBack(_) => Some(Guard::new(Vec::new())),
            Undo::Remove(_) => None,
        },
    }
    .into();
    // Also over what is finished here after the engine.
    let touched = undo.touched();
    let _watches = arke_core::watches::hold(touched.iter().map(PathBuf::as_path));
    HIDE_PROGRESS.set(true);
    let result = undo_with(undo, owner, false, Some(&recorder));
    HIDE_PROGRESS.set(false);
    // SAFETY: recorder wraps the Recorder created above on this thread; as_impl returns it.
    let sink = unsafe { windows::core::AsImpl::<Recorder>::as_impl(&recorder) };
    let failed = failures(sink.failed.take());
    let result = match undo {
        Undo::PutBack(items) => {
            match super::long_retry::complete_put_back(items, result, &failed, progress) {
                Ok(completed) => return completed,
                Err(as_it_was) => as_it_was,
            }
        }
        Undo::Remove(_) => result,
    };
    let refused: Vec<ItemFailure> = failed
        .into_iter()
        .filter(|f| f.reason == arke_core::failure::FailReason::NameTaken)
        .collect();
    if refused.is_empty() {
        result
    } else {
        Err(PlatformError::Items { failed: refused })
    }
}

fn undo_with(
    undo: &Undo,
    owner: Option<WindowRef>,
    silent: bool,
    sink: Option<&IFileOperationProgressSink>,
) -> Result<OpOutcome, PlatformError> {
    // Arke's own folder watches inside the items would keep them where they are (#1131).
    let touched = undo.touched();
    let _watches = arke_core::watches::hold(touched.iter().map(PathBuf::as_path));
    match undo {
        // Created items already gone count as undone.
        Undo::Remove(paths) => {
            // More than the Recycle Bin holds: Windows asks about it, as for its own undo.
            let mut limits = fast_recycle::Limits::default();
            let fits = paths
                .iter()
                .all(|path| matches!(limits.take(path, None, &|| false), Fit::Bin(_)));
            WINDOWS_ASKS.set(!fits);
            let result = run(
                &FileOp::Delete {
                    paths: paths.clone(),
                    recycle: true,
                },
                owner,
                silent,
                sink,
                &mut Vec::new(),
                // An undo isn't offered for undo itself: without the sink only its progress is
                // lost.
                &mut false,
                None,
                false,
            );
            WINDOWS_ASKS.set(false);
            result
        }
        Undo::PutBack(items) => undo_put_back(items, owner, silent, sink),
    }
}

fn undo_put_back(
    items: &[PutBack],
    owner: Option<WindowRef>,
    silent: bool,
    sink: Option<&IFileOperationProgressSink>,
) -> Result<OpOutcome, PlatformError> {
    let _com = Com::init()?;
    let mut refused = Vec::new();
    let mut final_result = Ok(OpOutcome::Done);
    for wave in put_back_waves(items) {
        // SAFETY: COM is initialized on this thread.
        let fo: IFileOperation = unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_ALL) }?;
        let mut queued = 0usize;
        // Told to the shell after the wave, or if it stops early on an error.
        let mut direct = shell_notify::Pending::default();
        for item in wave {
            if put_back_directly(item, &mut refused, &mut direct) {
                continue;
            }
            queued += 1;
            let w = wide(long_path::shell_form(Path::new(&item.now)).as_os_str());
            // SAFETY: w is a NUL-terminated wide string that outlives the call.
            let now = unsafe {
                SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(w.as_ptr()), None)
            }
            .map_err(|e| {
                log::warn!("undo: {} can't be found: {e}", item.now);
                if long_path::engine_cannot_take(Path::new(&item.now)) {
                    return PlatformError::Path {
                        path: PathBuf::from(&item.now),
                        source: e.into(),
                    };
                }
                PlatformError::Missing {
                    name: item.name.clone(),
                }
            })?;
            // A move that merged a folder into one of the same name moved its items one by
            // one and removed the folder they were in: it comes back for them.
            if let Err(error) = shell_notify::make_folders(&item.parent) {
                log::warn!("undo: {} can't be made: {error}", item.parent.display());
            }
            let name = wide(&item.name);
            // SAFETY: valid interfaces and a live wide string; no per-item sink.
            unsafe {
                fo.MoveItem(
                    &now,
                    &shell_item(&item.parent)?,
                    PCWSTR(name.as_ptr()),
                    None,
                )
            }?;
        }
        // What went back here is done: the engine tells the shell about the rest itself.
        drop(direct);
        if queued == 0 {
            if !refused.is_empty() {
                break;
            }
            continue;
        }
        let cookie = sink.and_then(|sink| {
            // SAFETY: valid interfaces; the sink stays registered until Unadvise below.
            unsafe { fo.Advise(sink) }
                .inspect_err(|e| {
                    log::warn!("copy engine didn't take the progress sink: {e}");
                })
                .ok()
        });
        // With Arke's sink, which refuses any old name that is taken now, a name taken in the
        // moment after its look gets a new one instead of a question. Without it Windows asks
        // as it always did, but only where its window is shown: with Arke's progress
        // (`FOF_SILENT`) the engine would wait on a question nobody sees (#642), so the name
        // is renamed then too.
        let flags = if cookie.is_some() || HIDE_PROGRESS.get() {
            FOF_RENAMEONCOLLISION | FOF_NOCONFIRMMKDIR
        } else {
            FILEOPERATION_FLAGS(0)
        };
        // SAFETY: COM is initialized on this thread and fo was created on it.
        final_result = unsafe { finish(&fo, flags, owner, silent, false) };
        if let Some(cookie) = cookie {
            // The operation is over and fo is released right after, sink and all: nothing to
            // do if this fails.
            // SAFETY: the cookie came from Advise on this operation.
            let _ = unsafe { fo.Unadvise(cookie) };
        }
        if final_result.is_err()
            || matches!(final_result, Ok(OpOutcome::Cancelled))
            || !refused.is_empty()
        {
            break;
        }
    }
    forget_recycled(items.iter().map(|item| item.now.as_str()));
    with_failures(final_result, refused)
}

/// Splits `items` into sequential waves whose source (`now`) and target (`parent/name`) paths are
/// mutually disjoint. Independent moves/recycles stay in one wave; bulk-rename chains and swap
/// cycles flush between waves so each intermediate temp path exists when the next wave runs.
fn put_back_waves(items: &[PutBack]) -> Vec<&[PutBack]> {
    use std::collections::HashSet;
    let mut waves: Vec<&[PutBack]> = Vec::new();
    let mut start = 0usize;
    let mut wave_sources: HashSet<String> = HashSet::new();
    let mut wave_targets: HashSet<String> = HashSet::new();
    for (idx, item) in items.iter().enumerate() {
        let src_key = arke_core::path::key(Path::new(&item.now));
        let dst_key = arke_core::path::key(&item.parent.join(&item.name));
        let conflicts = wave_targets.contains(&src_key)
            || wave_sources.contains(&src_key)
            || wave_sources.contains(&dst_key)
            || wave_targets.contains(&dst_key);
        if conflicts && idx > start {
            waves.push(&items[start..idx]);
            start = idx;
            wave_sources.clear();
            wave_targets.clear();
        }
        wave_sources.insert(src_key);
        wave_targets.insert(dst_key);
    }
    if start < items.len() {
        waves.push(&items[start..]);
    }
    waves
}

/// Puts `item` back by renaming it with `\\?\` paths when where it is, or where it goes back to, is
/// past `MAX_PATH` (#645): the shell can't take such a path on a share, and on a drive the engine
/// would work by 8.3 names. Returns whether it was handled here; one that goes back to another
/// volume is left to the engine, which copies, and to
/// [`complete_put_back`](super::long_retry::complete_put_back) after it. A name taken now is
/// refused, never replaced, as the sink refuses it for the engine ([`guard`](super::guard)); that
/// and any other failure go to `failed`, and what was put back to `moved`, for the shell.
fn put_back_directly(
    item: &PutBack,
    failed: &mut Vec<ItemFailure>,
    moved: &mut shell_notify::Pending,
) -> bool {
    use arke_core::failure::{FailReason, from_hresult};
    use arke_core::path::over_max_path;
    let now = Path::new(&item.now);
    let target = item.parent.join(&item.name);
    if !over_max_path(now) && !over_max_path(&target) {
        return false;
    }
    // A move that merged a folder into one of the same name removed the folder its items were
    // in: it comes back for them.
    if let Err(error) = shell_notify::make_folders(&item.parent) {
        log::warn!("undo: {} can't be made: {error}", item.parent.display());
    }
    match long_path::rename(now, &target) {
        Ok(change) => {
            moved.push(change);
            true
        }
        Err(error)
            if error.code() == windows::Win32::Foundation::ERROR_NOT_SAME_DEVICE.to_hresult() =>
        {
            false
        }
        Err(error) => {
            let reason = from_hresult(error.code().0);
            let at = if reason == FailReason::NameTaken {
                target
            } else {
                now.to_path_buf()
            };
            failed.push(ItemFailure::new(at, reason, message(&error)));
            true
        }
    }
}

#[cfg(test)]
mod rename_cycle_tests {
    use super::*;
    use crate::windows::fileops::engine::perform_recorded;

    #[test]
    fn rename_many_swap_cycle_and_chain_execute_and_undo_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, b"alpha").unwrap();
        std::fs::write(&b, b"beta").unwrap();

        // 3-step swap cycle using a temp hop (just as `bulk_rename::plan_rename_ops` emits).
        let tmp_name = ".__arke_ren_0_0";
        let tmp_path = dir.path().join(tmp_name);
        let swap = FileOp::RenameMany {
            items: vec![
                (a.clone(), tmp_name.to_owned()),
                (b.clone(), "a.txt".to_owned()),
                (tmp_path, "b.txt".to_owned()),
            ],
        };
        let (res, undo_rec) = perform_recorded(&swap, None, true, None, None, false);
        assert_eq!(res.unwrap(), OpOutcome::Done);
        assert_eq!(std::fs::read(&a).unwrap(), b"beta");
        assert_eq!(std::fs::read(&b).unwrap(), b"alpha");

        let undo_op = undo_rec.recorded().expect("recorded undo for swap");
        assert_eq!(undo(&undo_op, None, true).unwrap(), OpOutcome::Done);
        assert_eq!(std::fs::read(&a).unwrap(), b"alpha");
        assert_eq!(std::fs::read(&b).unwrap(), b"beta");

        // Non-cyclic chain: b -> c, a -> b.
        let c = dir.path().join("c.txt");
        let chain = FileOp::RenameMany {
            items: vec![
                (b.clone(), "c.txt".to_owned()),
                (a.clone(), "b.txt".to_owned()),
            ],
        };
        let (res, undo_rec) = perform_recorded(&chain, None, true, None, None, false);
        assert_eq!(res.unwrap(), OpOutcome::Done);
        assert!(!a.exists());
        assert_eq!(std::fs::read(&b).unwrap(), b"alpha");
        assert_eq!(std::fs::read(&c).unwrap(), b"beta");

        let undo_op = undo_rec.recorded().expect("recorded undo for chain");
        assert_eq!(undo(&undo_op, None, true).unwrap(), OpOutcome::Done);
        assert!(!c.exists());
        assert_eq!(std::fs::read(&a).unwrap(), b"alpha");
        assert_eq!(std::fs::read(&b).unwrap(), b"beta");
    }
}
