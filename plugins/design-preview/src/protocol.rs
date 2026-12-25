//! Shared JSON-lines protocol, format catalog, and Arke plugin installation/config helpers.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Manifest schema version understood by Arke's preview plugin host.
pub(crate) const MANIFEST_SCHEMA: u32 = 1;
/// Stable plugin identifier used as the folder name under `%APPDATA%\Arke\plugins\`.
pub(crate) const PLUGIN_ID: &str = "design-preview";
/// Human-readable plugin name displayed in Foldy Settings and preview details.
pub(crate) const PLUGIN_NAME: &str = "Foldy Design Preview";
/// Executable filename stored inside `%APPDATA%\Arke\plugins\design-preview\`.
#[cfg(windows)]
pub(crate) const INSTALLED_EXE_NAME: &str = "arke-design-preview.exe";
/// Executable filename stored inside the plugins folder on non-Windows platforms.
#[cfg(not(windows))]
pub(crate) const INSTALLED_EXE_NAME: &str = "arke-design-preview";

/// Logical group of formats shown in the companion app UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FormatGroup {
    /// Adobe Photoshop & Illustrator.
    Adobe,
    /// CorelDRAW vector drawings.
    Corel,
    /// Print, layout & illustration formats (EPS, INDD, Affinity, Krita, GIMP, Clip Studio, Sketch).
    OtherDesign,
    /// 3D meshes (STL, OBJ, GLB).
    Mesh3d,
    /// 2D/3D CAD drawings (DXF).
    Cad,
}

impl FormatGroup {
    /// All groups in display order.
    pub(crate) const ALL: [Self; 5] = [
        Self::Adobe,
        Self::Corel,
        Self::OtherDesign,
        Self::Mesh3d,
        Self::Cad,
    ];

    /// Section title shown in the companion GUI.
    pub(crate) const fn title(self) -> &'static str {
        match self {
            Self::Adobe => "Adobe Design",
            Self::Corel => "CorelDRAW",
            Self::OtherDesign => "Illustration & Layout",
            Self::Mesh3d => "3D Models",
            Self::Cad => "CAD Drawings",
        }
    }

    /// Short description of how this group is rendered.
    pub(crate) const fn subtitle(self) -> &'static str {
        match self {
            Self::Adobe => "Full PSD/PSB composite + multi-page AI vector",
            Self::Corel => "ZIP / RIFF previews + Windows Shell fallback",
            Self::OtherDesign => "Embedded previews, XMP & container assets",
            Self::Mesh3d => "Pure-Rust shaded 3D Z-buffer studio renderer",
            Self::Cad => "Pure-Rust dark-blueprint vector renderer",
        }
    }
}

/// Static descriptor for one supported file format.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FormatSpec {
    /// Lowercase file extension without leading dot.
    pub(crate) ext: &'static str,
    /// Short display label.
    pub(crate) label: &'static str,
    /// Logical group.
    pub(crate) group: FormatGroup,
}

/// All 20 specialized design, print, 3D, and CAD formats supported by Arke Design Preview.
pub(crate) const ALL_FORMATS: &[FormatSpec] = &[
    FormatSpec {
        ext: "psd",
        label: "Photoshop (.psd)",
        group: FormatGroup::Adobe,
    },
    FormatSpec {
        ext: "psb",
        label: "Photoshop Large (.psb)",
        group: FormatGroup::Adobe,
    },
    FormatSpec {
        ext: "ai",
        label: "Illustrator (.ai)",
        group: FormatGroup::Adobe,
    },
    FormatSpec {
        ext: "cdr",
        label: "CorelDRAW (.cdr)",
        group: FormatGroup::Corel,
    },
    FormatSpec {
        ext: "tif",
        label: "Print TIFF (.tif)",
        group: FormatGroup::OtherDesign,
    },
    FormatSpec {
        ext: "tiff",
        label: "Print TIFF (.tiff)",
        group: FormatGroup::OtherDesign,
    },
    FormatSpec {
        ext: "eps",
        label: "Encapsulated PS (.eps)",
        group: FormatGroup::OtherDesign,
    },
    FormatSpec {
        ext: "indd",
        label: "InDesign (.indd)",
        group: FormatGroup::OtherDesign,
    },
    FormatSpec {
        ext: "af",
        label: "Affinity (.af)",
        group: FormatGroup::OtherDesign,
    },
    FormatSpec {
        ext: "afdesign",
        label: "Affinity Designer (.afdesign)",
        group: FormatGroup::OtherDesign,
    },
    FormatSpec {
        ext: "afphoto",
        label: "Affinity Photo (.afphoto)",
        group: FormatGroup::OtherDesign,
    },
    FormatSpec {
        ext: "afpub",
        label: "Affinity Publisher (.afpub)",
        group: FormatGroup::OtherDesign,
    },
    FormatSpec {
        ext: "kra",
        label: "Krita (.kra)",
        group: FormatGroup::OtherDesign,
    },
    FormatSpec {
        ext: "xcf",
        label: "GIMP (.xcf)",
        group: FormatGroup::OtherDesign,
    },
    FormatSpec {
        ext: "clip",
        label: "Clip Studio (.clip)",
        group: FormatGroup::OtherDesign,
    },
    FormatSpec {
        ext: "sketch",
        label: "Sketch (.sketch)",
        group: FormatGroup::OtherDesign,
    },
    FormatSpec {
        ext: "stl",
        label: "STL Mesh (.stl)",
        group: FormatGroup::Mesh3d,
    },
    FormatSpec {
        ext: "obj",
        label: "Wavefront OBJ (.obj)",
        group: FormatGroup::Mesh3d,
    },
    FormatSpec {
        ext: "glb",
        label: "glTF Binary (.glb)",
        group: FormatGroup::Mesh3d,
    },
    FormatSpec {
        ext: "dxf",
        label: "AutoCAD DXF (.dxf)",
        group: FormatGroup::Cad,
    },
];

/// Quality presets offered in the GUI.
pub(crate) const QUALITY_PRESETS: &[(u32, &str)] = &[
    (800, "Fast (800 px)"),
    (1600, "Balanced (1600 px)"),
    (2400, "High (2400 px)"),
];

/// One stdio JSON-lines request sent by Arke to `--serve`.
#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct RenderRequest {
    /// Monotonic request id echoed back in [`RenderResponse`].
    pub(crate) id: u64,
    /// Operation name (`"render"`).
    #[serde(default)]
    pub(crate) op: String,
    /// Local file path to preview.
    pub(crate) path: PathBuf,
    /// Zero-based page index.
    #[serde(default)]
    pub(crate) page: u32,
    /// Maximum rendered long-side dimension in pixels.
    #[serde(default = "default_max_side")]
    pub(crate) max_side: u32,
}

const fn default_max_side() -> u32 {
    1600
}

/// One stdio JSON-lines response written by `--serve` back to Arke.
#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct RenderResponse {
    /// Echoed request id.
    pub(crate) id: u64,
    /// Whether rendering succeeded.
    pub(crate) ok: bool,
    /// Rendered PNG width in pixels.
    pub(crate) width: u32,
    /// Rendered PNG height in pixels.
    pub(crate) height: u32,
    /// Zero-based page index rendered.
    pub(crate) page: u32,
    /// Total pages / artboards (at least 1 when `ok`).
    pub(crate) pages: u32,
    /// Base64-encoded PNG image bytes when `ok`.
    pub(crate) png_base64: Option<String>,
    /// Structured metadata rows shown in Arke's Details list.
    pub(crate) meta: Vec<(String, String)>,
    /// Human-readable reason when `ok` is `false`.
    pub(crate) error: Option<String>,
}

/// On-disk `plugin.json` manifest read by Arke.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PluginManifest {
    /// Schema version (`1`).
    pub(crate) schema: u32,
    /// Stable identifier (`"design-preview"`).
    pub(crate) id: String,
    /// Human-readable display name.
    pub(crate) name: String,
    /// Plugin version.
    pub(crate) version: String,
    /// Executable filename or path.
    pub(crate) executable: String,
    /// Worker CLI arguments (`["--serve"]`).
    pub(crate) args: Vec<String>,
    /// Whether the plugin is enabled in Arke.
    pub(crate) enabled: bool,
    /// Enabled lowercase extensions.
    pub(crate) extensions: Vec<String>,
    /// Preferred long-side resolution.
    pub(crate) max_side: Option<u32>,
}

/// Companion app configuration saved alongside `plugin.json` (`config.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PluginConfig {
    /// Master enable switch mirrored into `plugin.json`.
    pub(crate) enabled: bool,
    /// Enabled file extensions.
    pub(crate) extensions: BTreeSet<String>,
    /// All extensions known when this config was last written (so newly added formats in plugin
    /// upgrades auto-enable without overriding formats the user explicitly disabled).
    #[serde(default)]
    pub(crate) known_extensions: BTreeSet<String>,
    /// Long-side render resolution preset (`800`, `1600`, or `2400`).
    pub(crate) max_side: u32,
    /// Allow falling back to installed Windows Shell Thumbnail Providers (e.g. CorelDRAW).
    pub(crate) allow_shell_fallback: bool,
}

impl Default for PluginConfig {
    fn default() -> Self {
        let all: BTreeSet<String> = ALL_FORMATS.iter().map(|f| f.ext.to_owned()).collect();
        Self {
            enabled: true,
            extensions: all.clone(),
            known_extensions: all,
            max_side: 1600,
            allow_shell_fallback: true,
        }
    }
}

impl PluginConfig {
    /// Enables any newly added format in [`ALL_FORMATS`] that did not exist when this config was
    /// saved, while preserving user opt-outs for previously known formats.
    fn merge_new_formats(&mut self) {
        if self.known_extensions.is_empty() {
            // Upgrade from pre-`known_extensions` configs: mark existing enabled extensions as
            // known plus auto-enable formats added after the initial plugin release.
            self.known_extensions = self.extensions.clone();
            for ext in ["tif", "tiff", "af"] {
                self.extensions.insert(ext.to_owned());
                self.known_extensions.insert(ext.to_owned());
            }
            return;
        }
        for spec in ALL_FORMATS {
            if self.known_extensions.insert(spec.ext.to_owned()) {
                self.extensions.insert(spec.ext.to_owned());
            }
        }
    }

    /// Builds the `plugin.json` manifest for `executable`.
    pub(crate) fn to_manifest(&self, executable: String) -> PluginManifest {
        PluginManifest {
            schema: MANIFEST_SCHEMA,
            id: PLUGIN_ID.to_owned(),
            name: PLUGIN_NAME.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            executable,
            args: vec!["--serve".to_owned()],
            enabled: self.enabled,
            extensions: self.extensions.iter().cloned().collect(),
            max_side: Some(self.max_side.clamp(256, 3200)),
        }
    }
}

/// Target plugin directory inside Arke's roaming config (`%APPDATA%\Arke\plugins\design-preview`).
pub(crate) fn plugin_install_dir() -> Option<PathBuf> {
    arke_platform::paths::roaming_file("plugins").map(|p| p.join(PLUGIN_ID))
}

/// Loads [`PluginConfig`] from `dir/config.json` (falling back to `dir/plugin.json`, else defaults).
pub(crate) fn load_config_in(dir: &Path) -> PluginConfig {
    if let Ok(raw) = std::fs::read_to_string(dir.join("config.json"))
        && let Ok(mut cfg) = serde_json::from_str::<PluginConfig>(&raw)
    {
        cfg.merge_new_formats();
        return cfg;
    }
    if let Ok(raw) = std::fs::read_to_string(dir.join("plugin.json"))
        && let Ok(manifest) = serde_json::from_str::<PluginManifest>(&raw)
    {
        let mut cfg = PluginConfig {
            enabled: manifest.enabled,
            extensions: manifest.extensions.into_iter().collect(),
            known_extensions: BTreeSet::new(),
            max_side: manifest.max_side.unwrap_or(1600),
            allow_shell_fallback: true,
        };
        cfg.merge_new_formats();
        return cfg;
    }
    PluginConfig::default()
}

/// Loads [`PluginConfig`] from the current install directory (or beside the current exe).
pub(crate) fn load_active_config() -> PluginConfig {
    if let Some(dir) = plugin_install_dir()
        && (dir.join("config.json").is_file() || dir.join("plugin.json").is_file())
    {
        return load_config_in(&dir);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
        && dir.join("config.json").is_file()
    {
        return load_config_in(dir);
    }
    PluginConfig::default()
}

/// Writes `config.json` and (if already installed) updates `plugin.json` atomically so Arke picks
/// up toggled formats immediately without a restart.
pub(crate) fn save_config_in(dir: &Path, config: &PluginConfig) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let cfg_json =
        serde_json::to_string_pretty(config).map_err(|e| std::io::Error::other(e.to_string()))?;
    atomic_write(&dir.join("config.json"), cfg_json.as_bytes())?;
    let manifest_path = dir.join("plugin.json");
    if manifest_path.is_file() {
        let exe_name = read_existing_executable(&manifest_path)
            .unwrap_or_else(|| INSTALLED_EXE_NAME.to_owned());
        let manifest = config.to_manifest(exe_name);
        let manifest_json = serde_json::to_string_pretty(&manifest)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        atomic_write(&manifest_path, manifest_json.as_bytes())?;
    }
    Ok(())
}

fn read_existing_executable(manifest_path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(manifest_path).ok()?;
    let manifest: PluginManifest = serde_json::from_str(&raw).ok()?;
    (!manifest.executable.trim().is_empty()).then_some(manifest.executable)
}

/// Whether `plugin.json` and the worker executable are currently installed in Arke's plugins dir.
pub(crate) fn is_installed_in(dir: &Path) -> bool {
    let manifest_path = dir.join("plugin.json");
    let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_str::<PluginManifest>(&raw) else {
        return false;
    };
    let exe_path = Path::new(&manifest.executable);
    let resolved = if exe_path.is_absolute() {
        exe_path.to_path_buf()
    } else {
        dir.join(exe_path)
    };
    resolved.is_file()
}

/// Installs (or updates) this binary and writes `plugin.json` + `config.json` inside `dir`.
///
/// Copies the current executable into `dir` (unless already running from `dir`) so deleting or
/// moving the downloaded `.exe` never breaks Arke's preview worker and `plugin.json` always points
/// to a binary strictly inside `dir`.
pub(crate) fn install_into(dir: &Path, config: &PluginConfig) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let target_exe = dir.join(INSTALLED_EXE_NAME);
    let current = std::env::current_exe()?;
    if !paths_refer_to_same_file(&current, &target_exe) {
        copy_exe(&current, &target_exe)?;
    }
    write_manifest_and_config(dir, config, INSTALLED_EXE_NAME.to_owned())?;
    Ok(dir.to_path_buf())
}

fn unique_tmp_path(dst: &Path, tag: &str) -> PathBuf {
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = dst.file_name().unwrap_or_default().to_string_lossy();
    dst.with_file_name(format!(".{name}.{tag}-{}-{seq}", std::process::id()))
}

fn copy_exe(src: &Path, dst: &Path) -> std::io::Result<()> {
    let tmp = unique_tmp_path(dst, "tmp");
    std::fs::copy(src, &tmp)?;
    if let Err(first_err) = std::fs::rename(&tmp, dst) {
        // On Windows `rename` fails if `dst` exists or is currently running. Windows allows
        // renaming a running `.exe` out of the way, so move `dst` aside before swapping `tmp` in.
        let displaced = unique_tmp_path(dst, "old");
        if dst.exists()
            && std::fs::remove_file(dst).is_err()
            && std::fs::rename(dst, &displaced).is_err()
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(first_err);
        }
        if let Err(err) = std::fs::rename(&tmp, dst) {
            if displaced.exists() {
                let _ = std::fs::rename(&displaced, dst);
            }
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        let _ = std::fs::remove_file(&displaced);
    }
    Ok(())
}

fn write_manifest_and_config(
    dir: &Path,
    config: &PluginConfig,
    executable: String,
) -> std::io::Result<()> {
    let cfg_json =
        serde_json::to_string_pretty(config).map_err(|e| std::io::Error::other(e.to_string()))?;
    atomic_write(&dir.join("config.json"), cfg_json.as_bytes())?;
    let manifest = config.to_manifest(executable);
    let manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    atomic_write(&dir.join("plugin.json"), manifest_json.as_bytes())?;
    Ok(())
}

/// Removes `plugin.json` from `dir` so Arke immediately stops invoking this plugin (and removes
/// the copied binary if not currently running from `dir`).
pub(crate) fn uninstall_from(dir: &Path) -> std::io::Result<()> {
    let manifest = dir.join("plugin.json");
    if manifest.is_file() {
        std::fs::remove_file(&manifest)?;
    }
    let cfg = dir.join("config.json");
    if cfg.is_file() {
        let _ = std::fs::remove_file(&cfg);
    }
    let installed_exe = dir.join(INSTALLED_EXE_NAME);
    if installed_exe.is_file()
        && !std::env::current_exe().is_ok_and(|c| paths_refer_to_same_file(&c, &installed_exe))
    {
        let _ = std::fs::remove_file(&installed_exe);
    }
    let _ = std::fs::remove_dir(dir);
    Ok(())
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = unique_tmp_path(path, "tmp");
    std::fs::write(&tmp, bytes)?;
    if let Err(first_err) = std::fs::rename(&tmp, path) {
        let backup = unique_tmp_path(path, "bak");
        let moved_old = path.exists() && std::fs::rename(path, &backup).is_ok();
        match std::fs::rename(&tmp, path) {
            Ok(()) => {
                if moved_old {
                    let _ = std::fs::remove_file(&backup);
                }
            }
            Err(err) => {
                if moved_old {
                    let _ = std::fs::rename(&backup, path);
                }
                let _ = std::fs::remove_file(&tmp);
                return Err(if moved_old { err } else { first_err });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_update_and_uninstall_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let install_dir = dir.path().join(PLUGIN_ID);
        assert!(!is_installed_in(&install_dir));

        let mut cfg = PluginConfig::default();
        assert_eq!(cfg.extensions.len(), ALL_FORMATS.len());
        install_into(&install_dir, &cfg).unwrap();
        assert!(is_installed_in(&install_dir));

        cfg.extensions.remove("dxf");
        cfg.max_side = 2400;
        save_config_in(&install_dir, &cfg).unwrap();

        let reloaded = load_config_in(&install_dir);
        assert_eq!(reloaded.max_side, 2400);
        assert!(!reloaded.extensions.contains("dxf"));
        assert!(reloaded.extensions.contains("psd"));

        let manifest: PluginManifest = serde_json::from_str(
            &std::fs::read_to_string(install_dir.join("plugin.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest.schema, MANIFEST_SCHEMA);
        assert!(!manifest.extensions.contains(&"dxf".to_owned()));
        assert_eq!(manifest.max_side, Some(2400));

        uninstall_from(&install_dir).unwrap();
        assert!(!is_installed_in(&install_dir));
    }

    #[test]
    fn upgrade_auto_enables_new_formats_and_keeps_opt_outs() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = PluginConfig::default();
        // Simulate a config written before `.af` existed where the user opted out of `.dxf`.
        cfg.extensions.remove("af");
        cfg.known_extensions.remove("af");
        cfg.extensions.remove("dxf");
        save_config_in(dir.path(), &cfg).unwrap();

        let upgraded = load_config_in(dir.path());
        assert!(upgraded.extensions.contains("af"));
        assert!(upgraded.known_extensions.contains("af"));
        assert!(!upgraded.extensions.contains("dxf"));

        // Legacy config without `known_extensions` also auto-enables `tif`, `tiff`, and `af`.
        let legacy_json = r#"{"enabled":true,"extensions":["psd","ai"],"max_side":1600,"allow_shell_fallback":true}"#;
        std::fs::write(dir.path().join("config.json"), legacy_json).unwrap();
        let legacy = load_config_in(dir.path());
        assert!(legacy.extensions.contains("tif"));
        assert!(legacy.extensions.contains("tiff"));
        assert!(legacy.extensions.contains("af"));
        assert!(legacy.extensions.contains("psd"));
        assert!(!legacy.extensions.contains("dxf"));
    }
}
