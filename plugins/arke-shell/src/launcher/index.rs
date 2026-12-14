//! Off-UI-thread Start Menu `.lnk` indexer and `nucleo` fuzzy search ranking.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use nucleo::pattern::{CaseMatching, Normalization, Pattern};
use nucleo::{Config, Matcher, Utf32Str};

/// Maximum recursion depth when walking Start Menu directories (prevents cycle/DoS).
const MAX_SCAN_DEPTH: usize = 6;
/// Hard cap on indexed shortcuts so a corrupt Start Menu never exhausts memory.
const MAX_INDEXED_APPS: usize = 2_000;

/// One launchable application indexed for the App Launcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AppEntry {
    /// Stable lowercase identifier.
    pub(crate) id: String,
    /// Human-readable application title.
    pub(crate) name: String,
    /// `.lnk` path, `.exe` path, or AUMID string used to launch the app.
    pub(crate) target: String,
    /// Resolved executable path used for crisp arrow-free icon extraction (falls back to `target`).
    pub(crate) icon_path: String,
    /// Category / parent Start Menu folder label.
    pub(crate) category: String,
    /// `true` when `target` is a Store/MSIX AUMID requiring `IApplicationActivationManager`.
    pub(crate) is_aumid: bool,
}

/// Scans per-user and all-users Start Menu folders off the UI thread, prepending Arke Files
/// without duplicating an existing `Arke` shortcut.
#[must_use]
pub(crate) fn scan_installed_apps() -> Vec<AppEntry> {
    let mut apps = Vec::new();
    let mut seen_names = BTreeSet::new();
    let mut seen_exes = BTreeSet::new();

    if let Some(arke) = crate::host::find_arke_exe() {
        let target = arke.to_string_lossy().into_owned();
        seen_names.insert("arke".to_owned());
        seen_names.insert("arke files".to_owned());
        seen_exes.insert("arke.exe".to_owned());
        apps.push(AppEntry {
            id: "arke-files".to_owned(),
            name: "Arke".to_owned(),
            icon_path: target.clone(),
            target,
            category: "Arke".to_owned(),
            is_aumid: false,
        });
    }

    for root in start_menu_roots() {
        walk_dir(&root, &root, 0, &mut seen_names, &mut seen_exes, &mut apps);
    }

    apps.sort_by_key(|a| a.name.to_lowercase());
    apps
}

fn start_menu_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            roots.push(
                PathBuf::from(appdata)
                    .join("Microsoft")
                    .join("Windows")
                    .join("Start Menu")
                    .join("Programs"),
            );
        }
        if let Some(program_data) = std::env::var_os("ProgramData") {
            roots.push(
                PathBuf::from(program_data)
                    .join("Microsoft")
                    .join("Windows")
                    .join("Start Menu")
                    .join("Programs"),
            );
        }
    }
    roots
}

fn walk_dir(
    root: &Path,
    dir: &Path,
    depth: usize,
    seen_names: &mut BTreeSet<String>,
    seen_exes: &mut BTreeSet<String>,
    out: &mut Vec<AppEntry>,
) {
    if depth > MAX_SCAN_DEPTH || out.len() >= MAX_INDEXED_APPS {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_INDEXED_APPS {
            break;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        // Skip symlinks/junctions to guarantee cycle-free traversal.
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_dir(root, &path, depth + 1, seen_names, seen_exes, out);
            continue;
        }
        let is_lnk = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"));
        let is_exe = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
        if !is_lnk && !is_exe {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let name = stem.trim();
        let name_lc = name.to_ascii_lowercase();
        if name.is_empty()
            || name_lc.contains("uninstall")
            || name_lc.contains("readme")
            || name_lc.contains("documentation")
            || name_lc.ends_with(" help")
        {
            continue;
        }
        let key = name.to_lowercase();
        if !seen_names.insert(key.clone()) {
            continue;
        }
        let target_str = path.to_string_lossy().into_owned();
        // Resolve `.lnk` -> real `.exe` for icon extraction so Windows doesn't bake the ugly
        // blue shortcut arrow badge onto Start Launcher icons!
        #[cfg(windows)]
        let icon_path = if is_lnk {
            crate::taskbar::pins::resolve_lnk_target(&path)
                .filter(|p| !crate::taskbar::pins::is_msi_advertised_target(p))
                .map_or_else(
                    || target_str.clone(),
                    |resolved| {
                        if let Some(fname) = resolved.file_name().and_then(|f| f.to_str()) {
                            let flc = fname.to_ascii_lowercase();
                            if flc == "arke.exe" && !seen_exes.insert(flc) {
                                return String::new();
                            }
                        }
                        resolved.to_string_lossy().into_owned()
                    },
                )
        } else {
            target_str.clone()
        };
        #[cfg(not(windows))]
        let icon_path = {
            let _ = &seen_exes;
            target_str.clone()
        };
        if icon_path.is_empty() {
            continue;
        }
        let category = path
            .parent()
            .and_then(|p| p.strip_prefix(root).ok())
            .and_then(|rel| rel.components().next())
            .map_or_else(
                || "Programs".to_owned(),
                |c| c.as_os_str().to_string_lossy().into_owned(),
            );
        out.push(AppEntry {
            id: key,
            name: name.to_owned(),
            target: target_str,
            icon_path,
            category,
            is_aumid: false,
        });
    }
}

/// Filters and ranks `apps` against `query` using `nucleo`, returning up to `limit` indices.
#[must_use]
pub(crate) fn fuzzy_rank(apps: &[AppEntry], query: &str, limit: usize) -> Vec<usize> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (0..apps.len().min(limit)).collect();
    }
    let mut matcher = Matcher::new(Config::DEFAULT);
    let pattern = Pattern::parse(trimmed, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, usize)> = Vec::new();

    for (idx, app) in apps.iter().enumerate() {
        buf.clear();
        let hay = Utf32Str::new(&app.name, &mut buf);
        if let Some(score) = pattern.score(hay, &mut matcher) {
            scored.push((score, idx));
        } else {
            buf.clear();
            let cat_hay = Utf32Str::new(&app.category, &mut buf);
            if let Some(score) = pattern.score(cat_hay, &mut matcher) {
                scored.push((score / 2, idx));
            }
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().take(limit).map(|(_, i)| i).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_rank_matches_and_orders_applications() {
        let apps = vec![
            AppEntry {
                id: "notepad".to_owned(),
                name: "Notepad".to_owned(),
                target: r"C:\Windows\notepad.exe".to_owned(),
                icon_path: r"C:\Windows\notepad.exe".to_owned(),
                category: "Accessories".to_owned(),
                is_aumid: false,
            },
            AppEntry {
                id: "arke".to_owned(),
                name: "Arke Files".to_owned(),
                target: r"C:\Arke\arke.exe".to_owned(),
                icon_path: r"C:\Arke\arke.exe".to_owned(),
                category: "Arke".to_owned(),
                is_aumid: false,
            },
            AppEntry {
                id: "calc".to_owned(),
                name: "Calculator".to_owned(),
                target: "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".to_owned(),
                icon_path: String::new(),
                category: "Utilities".to_owned(),
                is_aumid: true,
            },
        ];

        assert_eq!(fuzzy_rank(&apps, "", 10), vec![0, 1, 2]);
        let ranked = fuzzy_rank(&apps, "ark", 10);
        assert_eq!(ranked, vec![1]);
        let ranked_calc = fuzzy_rank(&apps, "clc", 10);
        assert_eq!(ranked_calc, vec![2]);
    }
}
