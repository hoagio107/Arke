//! Pure taskbar item model merging user-pinned apps with live top-level windows.

use std::collections::BTreeMap;

use crate::config::PinnedApp;

/// Decoded 24×24 RGBA icon snapshot for a running application window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AppIconBitmap {
    /// Width in pixels.
    pub(crate) width: u32,
    /// Height in pixels.
    pub(crate) height: u32,
    /// Straight RGBA pixel buffer (`width * height * 4`).
    pub(crate) rgba: Vec<u8>,
}

/// Snapshot of one live taskbar-eligible top-level window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunningWindow {
    /// Win32 `HWND` as integer.
    pub(crate) hwnd: isize,
    /// Window title text.
    pub(crate) title: String,
    /// Owning executable path (lowercase normalized for grouping when non-empty).
    pub(crate) exe_path: String,
    /// Display name derived from exe stem or title.
    pub(crate) app_name: String,
    /// Whether this window is the current foreground window.
    pub(crate) active: bool,
    /// Whether this window is minimized (`IsIconic`).
    pub(crate) minimized: bool,
    /// Optional decoded app icon bitmap (extracted off the UI thread).
    pub(crate) icon: Option<AppIconBitmap>,
}

/// One grouped button rendered in the Windows 11-style bottom taskbar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TaskbarSlot {
    /// Stable group key (lowercase normalized exe path or pinned ID).
    pub(crate) id: String,
    /// Human-readable label shown in tooltip and accessibility label.
    pub(crate) label: String,
    /// Launch target when clicked with no open windows (or Shift+Click / middle click).
    pub(crate) target: String,
    /// Optional launch arguments.
    pub(crate) args: String,
    /// Whether this app is pinned in `shell-config.json`.
    pub(crate) pinned: bool,
    /// Open windows belonging to this app group.
    pub(crate) windows: Vec<RunningWindow>,
    /// Whether any window in this group is the active foreground window.
    pub(crate) active: bool,
    /// Representative icon bitmap (if available).
    pub(crate) icon: Option<AppIconBitmap>,
}

/// Normalizes an executable or target path into a grouping key.
#[must_use]
pub(crate) fn normalize_app_key(target: &str) -> String {
    target
        .trim()
        .trim_matches('"')
        .replace('/', "\\")
        .to_ascii_lowercase()
}

/// Derives a friendly short application name from a full executable path.
#[must_use]
pub(crate) fn friendly_name_from_path(path: &str) -> String {
    let stem = std::path::Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("App");
    let mut chars = stem.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "App".to_owned(),
    }
}

/// Extracts a lowercase executable file name (e.g. `"zalo.exe"`) when `target` is a specific
/// non-generic `.exe` binary, enabling launcher-stub + versioned-subdir merging (like Zalo/Arke).
fn matchable_exe_name(target: &str) -> Option<String> {
    let norm = normalize_app_key(target);
    let is_exe = std::path::Path::new(&norm)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
    if !is_exe || norm.contains(r"\windows\installer\") {
        return None;
    }
    let name = norm.rsplit('\\').next()?;
    if matches!(
        name,
        "applicationframehost.exe"
            | "cmd.exe"
            | "conhost.exe"
            | "electron.exe"
            | "javaw.exe"
            | "java.exe"
            | "msedgewebview2.exe"
            | "powershell.exe"
            | "pwsh.exe"
            | "python.exe"
            | "pythonw.exe"
            | "rundll32.exe"
            | "wt.exe"
            | "chrome.exe"
    ) {
        return None;
    }
    Some(name.to_owned())
}

/// Checks whether a running window belongs to a pinned shortcut whose target is a `.lnk` or MSI
/// advertised stub (e.g., `CorelDRAW.lnk` matching `CorelDRW.exe` or title `"Doc.cdr - CorelDRAW"`).
fn matches_shortcut_pin(pin_label: &str, win: &RunningWindow) -> bool {
    let pin_lc = pin_label.trim().to_ascii_lowercase();
    if pin_lc.len() < 3 {
        return false;
    }
    if win.title.to_ascii_lowercase().contains(&pin_lc)
        || win.app_name.to_ascii_lowercase().contains(&pin_lc)
    {
        return true;
    }
    // Also match abbreviated exe names like `CorelDRW` against `CorelDRAW` (common prefix >= 6 chars).
    let pin_alnum: String = pin_lc.chars().filter(char::is_ascii_alphanumeric).collect();
    let app_alnum: String = win
        .app_name
        .to_ascii_lowercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    if pin_alnum.len() >= 6 && app_alnum.len() >= 6 {
        let common = pin_alnum
            .bytes()
            .zip(app_alnum.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        if common >= 6 {
            return true;
        }
    }
    false
}

/// Merges `pinned` apps and live `running` windows into ordered [`TaskbarSlot`]s while keeping
/// unpinned running apps in their stable first-seen order (`unpinned_order`) so clicking a window
/// never shuffles icon positions when Windows updates Z-order.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "single pass grouping pinned slots, stable unpinned ordering, and deterministic per-slot HWND sorting"
)]
pub(crate) fn build_slots_stable(
    pinned: &[PinnedApp],
    running: &[RunningWindow],
    unpinned_order: &mut Vec<String>,
) -> Vec<TaskbarSlot> {
    let mut slots: Vec<TaskbarSlot> = Vec::with_capacity(pinned.len() + running.len());
    let mut index_by_key: BTreeMap<String, usize> = BTreeMap::new();
    let mut index_by_exe: BTreeMap<String, usize> = BTreeMap::new();

    for pin in pinned {
        let key = normalize_app_key(&pin.target);
        let id = if key.is_empty() {
            pin.id.to_ascii_lowercase()
        } else {
            key
        };
        if index_by_key.contains_key(&id) {
            continue;
        }
        let ix = slots.len();
        index_by_key.insert(id.clone(), ix);
        if let Some(exe) = matchable_exe_name(&pin.target) {
            index_by_exe.entry(exe).or_insert(ix);
        }
        slots.push(TaskbarSlot {
            id,
            label: pin.name.clone(),
            target: pin.target.clone(),
            args: pin.args.clone(),
            pinned: true,
            windows: Vec::new(),
            active: false,
            icon: None,
        });
    }

    // Collect unpinned running groups into a map first so their taskbar order is governed solely
    // by `unpinned_order` (insertion order), NOT by `EnumWindows` volatile Z-order!
    let mut unpinned_map: BTreeMap<String, TaskbarSlot> = BTreeMap::new();
    let mut unpinned_by_exe: BTreeMap<String, String> = BTreeMap::new();

    for win in running {
        let key = if win.exe_path.is_empty() {
            format!("hwnd:{:x}", win.hwnd)
        } else {
            normalize_app_key(&win.exe_path)
        };
        let matched_pinned_ix = index_by_key
            .get(&key)
            .copied()
            .or_else(|| {
                matchable_exe_name(&win.exe_path).and_then(|exe| index_by_exe.get(&exe).copied())
            })
            .or_else(|| {
                slots.iter().position(|slot| {
                    slot.pinned
                        && (std::path::Path::new(&slot.target)
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
                            || slot
                                .target
                                .to_ascii_lowercase()
                                .contains(r"\windows\installer\"))
                        && matches_shortcut_pin(&slot.label, win)
                })
            });

        if let Some(ix) = matched_pinned_ix {
            let slot = &mut slots[ix];
            if win.active {
                slot.active = true;
            }
            if slot.icon.is_none() && win.icon.is_some() {
                slot.icon.clone_from(&win.icon);
            }
            slot.windows.push(win.clone());
            continue;
        }

        let unpinned_key = if unpinned_map.contains_key(&key) {
            key
        } else if let Some(exe) = matchable_exe_name(&win.exe_path)
            && let Some(existing_key) = unpinned_by_exe.get(&exe)
        {
            existing_key.clone()
        } else {
            if let Some(exe) = matchable_exe_name(&win.exe_path) {
                unpinned_by_exe.entry(exe).or_insert_with(|| key.clone());
            }
            key
        };

        if let Some(slot) = unpinned_map.get_mut(&unpinned_key) {
            if win.active {
                slot.active = true;
            }
            if slot.icon.is_none() && win.icon.is_some() {
                slot.icon.clone_from(&win.icon);
            }
            slot.windows.push(win.clone());
        } else {
            unpinned_map.insert(
                unpinned_key.clone(),
                TaskbarSlot {
                    id: unpinned_key,
                    label: if win.app_name.is_empty() {
                        win.title.clone()
                    } else {
                        win.app_name.clone()
                    },
                    target: win.exe_path.clone(),
                    args: String::new(),
                    pinned: false,
                    active: win.active,
                    icon: win.icon.clone(),
                    windows: vec![win.clone()],
                },
            );
        }
    }

    // Prune closed unpinned apps while keeping all still-open apps in their exact prior order.
    unpinned_order.retain(|k| unpinned_map.contains_key(k));

    // Append newly opened unpinned apps deterministically (ordered by lowest HWND) at the right.
    let mut new_keys: Vec<(isize, String)> = unpinned_map
        .iter()
        .filter(|(k, _)| !unpinned_order.contains(k))
        .map(|(k, s)| {
            let min_hwnd = s.windows.iter().map(|w| w.hwnd).min().unwrap_or(0);
            (min_hwnd, k.clone())
        })
        .collect();
    new_keys.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, k) in new_keys {
        unpinned_order.push(k);
    }

    for k in unpinned_order.iter() {
        if let Some(slot) = unpinned_map.remove(k) {
            slots.push(slot);
        }
    }

    // Sort windows within every slot stably by HWND so multi-window thumbnails never jump order.
    for slot in &mut slots {
        slot.windows.sort_by_key(|w| w.hwnd);
    }

    slots
}

/// Convenience wrapper for stateless tests.
#[cfg(test)]
#[must_use]
pub(crate) fn build_slots(pinned: &[PinnedApp], running: &[RunningWindow]) -> Vec<TaskbarSlot> {
    let mut order = Vec::new();
    build_slots_stable(pinned, running, &mut order)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_pinned_and_running_windows_without_duplication() {
        let pins = vec![PinnedApp {
            id: "arke".to_owned(),
            name: "Arke".to_owned(),
            target: r"C:\Programs\Arke\arke.exe".to_owned(),
            args: String::new(),
        }];
        let running = vec![
            RunningWindow {
                hwnd: 0x11,
                title: "Downloads — Arke".to_owned(),
                exe_path: r"c:\programs\arke\arke.exe".to_owned(),
                app_name: "Arke".to_owned(),
                active: true,
                minimized: false,
                icon: None,
            },
            RunningWindow {
                hwnd: 0x22,
                title: "Untitled — Notepad".to_owned(),
                exe_path: r"C:\Windows\notepad.exe".to_owned(),
                app_name: "Notepad".to_owned(),
                active: false,
                minimized: false,
                icon: None,
            },
            RunningWindow {
                hwnd: 0x33,
                title: "Notes.txt — Notepad".to_owned(),
                exe_path: r"C:\Windows\notepad.exe".to_owned(),
                app_name: "Notepad".to_owned(),
                active: false,
                minimized: true,
                icon: None,
            },
        ];

        let slots = build_slots(&pins, &running);
        assert_eq!(slots.len(), 2);
        assert!(slots[0].pinned);
        assert!(slots[0].active);
        assert_eq!(slots[0].windows.len(), 1);
        assert!(!slots[1].pinned);
        assert_eq!(slots[1].label, "Notepad");
        assert_eq!(slots[1].windows.len(), 2);
    }

    #[test]
    fn merges_versioned_subdirs_and_msi_shortcuts_without_duplicates() {
        let pins = vec![
            PinnedApp {
                id: "zalo".to_owned(),
                name: "Zalo".to_owned(),
                target: r"C:\Users\Admin\AppData\Local\Programs\Zalo\Zalo.exe".to_owned(),
                args: String::new(),
            },
            PinnedApp {
                id: "corel".to_owned(),
                name: "CorelDRAW".to_owned(),
                target: r"C:\Users\Admin\AppData\Roaming\Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar\CorelDRAW.lnk".to_owned(),
                args: String::new(),
            },
        ];
        let running = vec![
            RunningWindow {
                hwnd: 0x31,
                title: "Zalo".to_owned(),
                exe_path: r"C:\Users\Admin\AppData\Local\Programs\Zalo\Zalo-26.12.10\Zalo.exe"
                    .to_owned(),
                app_name: "Zalo".to_owned(),
                active: false,
                minimized: false,
                icon: None,
            },
            RunningWindow {
                hwnd: 0x32,
                title: "Bang gia.cdr — CorelDRAW 2024".to_owned(),
                exe_path: r"C:\Program Files\Corel\CorelDRW.exe".to_owned(),
                app_name: "CorelDRW".to_owned(),
                active: true,
                minimized: false,
                icon: None,
            },
        ];

        let slots = build_slots(&pins, &running);
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].label, "Zalo");
        assert_eq!(slots[0].windows.len(), 1);
        assert_eq!(slots[1].label, "CorelDRAW");
        assert_eq!(slots[1].windows.len(), 1);
        assert!(slots[1].active);
    }

    #[test]
    fn unpinned_slot_order_stays_stable_across_z_order_changes() {
        let win_a = RunningWindow {
            hwnd: 0x100,
            title: "Alpha".to_owned(),
            exe_path: r"C:\Apps\alpha.exe".to_owned(),
            app_name: "Alpha".to_owned(),
            active: true,
            minimized: false,
            icon: None,
        };
        let win_b = RunningWindow {
            hwnd: 0x200,
            title: "Beta".to_owned(),
            exe_path: r"C:\Apps\beta.exe".to_owned(),
            app_name: "Beta".to_owned(),
            active: false,
            minimized: false,
            icon: None,
        };
        let mut order = Vec::new();
        let first = build_slots_stable(&[], &[win_a.clone(), win_b.clone()], &mut order);
        assert_eq!(first[0].label, "Alpha");
        assert_eq!(first[1].label, "Beta");

        // Now user clicks Beta -> EnumWindows returns Beta first (Z-order flipped!).
        let mut win_b_active = win_b;
        win_b_active.active = true;
        let mut win_a_bg = win_a;
        win_a_bg.active = false;
        let second = build_slots_stable(&[], &[win_b_active, win_a_bg], &mut order);
        assert_eq!(second[0].label, "Alpha");
        assert_eq!(second[1].label, "Beta");
        assert!(second[1].active);
    }
}
