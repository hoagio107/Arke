// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Open Preview Plugin host for Arke's Preview Panel and Quick Look.
//!
//! Optional third-party or companion previewers (such as `arke-design-preview.exe` for PSD, AI,
//! CDR, EPS, INDD, Affinity, Krita, 3D meshes, and CAD drawings) register themselves by placing a
//! `plugin.json` manifest inside `%APPDATA%\Arke\plugins\<id>\` (or `<exe_dir>\data\plugins\<id>\`
//! in portable mode, or `<exe_dir>\plugins\<id>\`).
//!
//! Each enabled plugin runs out-of-process as a persistent stdio JSON-lines worker:
//! - Request (one line on stdin):
//!   `{"id":1,"op":"render","path":"C:\\...\\art.cdr","page":0,"max_side":1600}`
//! - Response (one line on stdout):
//!   `{"id":1,"ok":true,"width":1200,"height":900,"page":0,"pages":2,"png_base64":"...","meta":[["Format","CorelDRAW"]],"error":null}`
//!
//! Isolation guarantees:
//! - Plugin processes are spawned hidden (`as_background_helper` / `without_console`) and bound to
//!   Arke's Job Object (`end_with_arke`), so they never flash a console and exit with Arke.
//! - Every render request has a hard [`TIMEOUT`]; a wedged worker is killed and the preview falls
//!   back gracefully.
//! - A worker that crashes or exits idle mid-request is retried once; a broken executable enters
//!   [`SPAWN_COOLDOWN`] so rapid browsing never spawns storm loops.
//! - Manifest changes on disk are detected automatically via directory / manifest modification
//!   times, so toggling formats in a companion app takes effect immediately without restarting Arke.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant, SystemTime};

use arke_core::thumbs::Thumbnail;
use base64::Engine as _;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Supported `plugin.json` schema version.
pub(crate) const MANIFEST_SCHEMA: u32 = 1;
/// Hard per-request render timeout; a hung worker is killed so Arke's preview thread never stalls.
#[cfg(not(test))]
const TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const TIMEOUT: Duration = Duration::from_secs(3);
/// Cooldown after a plugin process fails to spawn.
#[cfg(not(test))]
const SPAWN_COOLDOWN: Duration = Duration::from_secs(30);
#[cfg(test)]
const SPAWN_COOLDOWN: Duration = Duration::from_millis(200);
/// Minimum interval between disk scans for manifest changes during rapid arrow-key browsing.
const MANIFEST_RECHECK: Duration = Duration::from_millis(800);
/// Hard cap on one stdout JSON line from a plugin (32 MiB — plenty for a 3200px PNG).
const MAX_REPLY_BYTES: usize = 32 * 1024 * 1024;
/// Maximum decoded pixel dimension accepted from a plugin response.
const MAX_DECODED_SIDE: u32 = 4096;

/// On-disk `plugin.json` manifest describing a preview plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PluginManifest {
    /// Must equal [`MANIFEST_SCHEMA`] (`1`).
    pub(crate) schema: u32,
    /// Stable identifier (folder name / worker pool key, e.g. `"design-preview"`).
    pub(crate) id: String,
    /// Human-readable display name shown in Settings and preview details.
    pub(crate) name: String,
    /// Semantic version string (optional).
    #[serde(default)]
    pub(crate) version: String,
    /// Executable path (relative to the plugin folder, or absolute).
    pub(crate) executable: String,
    /// Command-line arguments used to start the headless stdio worker (e.g. `["--serve"]`).
    #[serde(default)]
    pub(crate) args: Vec<String>,
    /// Whether the plugin is active.
    #[serde(default = "default_enabled")]
    pub(crate) enabled: bool,
    /// Lowercase file extensions (without leading dot) handled by this plugin.
    #[serde(default)]
    pub(crate) extensions: Vec<String>,
    /// Optional preferred long-side render cap (`256..=3200`).
    #[serde(default)]
    pub(crate) max_side: Option<u32>,
}

const fn default_enabled() -> bool {
    true
}

/// A validated plugin discovered on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PluginEntry {
    /// Directory containing `plugin.json`.
    pub(crate) dir: PathBuf,
    /// Resolved executable path verified to exist on disk.
    pub(crate) exe_path: PathBuf,
    /// Parsed and normalized manifest.
    pub(crate) manifest: PluginManifest,
}

impl PluginEntry {
    /// Whether this plugin is enabled and claims `ext` (case-insensitive, with or without dot).
    pub(crate) fn handles_extension(&self, ext: &str) -> bool {
        if !self.manifest.enabled {
            return false;
        }
        let needle = normalize_ext(ext);
        if needle.is_empty() {
            return false;
        }
        self.manifest.extensions.iter().any(|e| e == &needle)
    }
}

/// Rendered image and structured metadata returned by a preview plugin.
pub(crate) struct PluginRender {
    /// Decoded RGBA pixels ready for GPUI and dominant-color extraction.
    pub(crate) image: Thumbnail,
    /// Zero-based page index that was rendered.
    pub(crate) page: u32,
    /// Total pages / artboards reported by the plugin (at least 1).
    pub(crate) pages: u32,
    /// Key-value metadata rows displayed in the Preview Panel Details section.
    pub(crate) meta: Vec<(String, String)>,
    /// Identifier of the plugin that rendered this preview.
    pub(crate) plugin_id: String,
    /// Display name of the plugin that rendered this preview.
    pub(crate) plugin_name: String,
}

#[derive(Debug, Serialize)]
struct RenderRequest<'a> {
    id: u64,
    op: &'static str,
    path: &'a Path,
    page: u32,
    max_side: u32,
}

#[derive(Debug, Deserialize)]
struct RenderResponse {
    id: u64,
    ok: bool,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    page: u32,
    #[serde(default)]
    pages: u32,
    #[serde(default)]
    png_base64: Option<String>,
    #[serde(default)]
    meta: Vec<(String, String)>,
    #[serde(default)]
    error: Option<String>,
}

struct WorkerProcess {
    child: Child,
    stdin: ChildStdin,
    replies: flume::Receiver<RenderResponse>,
    exe_path: PathBuf,
    args: Vec<String>,
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct WorkerSlot {
    worker: Option<WorkerProcess>,
    next_id: u64,
    blocked_until: Option<Instant>,
    last_used: Option<Instant>,
}

#[derive(Default)]
struct ManifestCache {
    checked_at: Option<Instant>,
    fingerprint: Vec<(PathBuf, Option<SystemTime>)>,
    entries: Vec<PluginEntry>,
}

/// Cached discovered preview plugin manifests; read on background preview threads and Settings UI.
static MANIFEST_CACHE: LazyLock<Mutex<ManifestCache>> = LazyLock::new(Mutex::default);

/// Running per-plugin stdio worker processes; touched only from background preview threads.
static POOL: LazyLock<Mutex<HashMap<String, std::sync::Arc<Mutex<WorkerSlot>>>>> =
    LazyLock::new(Mutex::default);

/// Primary roaming plugins folder (`%APPDATA%\Arke\plugins`, or portable `data\plugins`).
/// Returns `None` under `cfg!(test)` so unit tests never pick up plugins installed in the user's
/// live profile.
pub(crate) fn plugins_dir() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    crate::paths::roaming_file("plugins")
}

/// All candidate roots scanned for plugins (roaming dir first, then optional `<exe_dir>\plugins`).
fn plugin_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(roaming) = plugins_dir() {
        roots.push(roaming);
    }
    if !cfg!(test)
        && let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let bundled = dir.join("plugins");
        if !roots.contains(&bundled) {
            roots.push(bundled);
        }
    }
    roots
}

/// Ensures the roaming plugins folder exists and returns its path.
pub(crate) fn ensure_plugins_dir() -> Option<PathBuf> {
    let dir = plugins_dir()?;
    let _ = std::fs::create_dir_all(&dir);
    Some(dir)
}

/// Normalizes an extension string to lowercase without leading dots or whitespace.
fn normalize_ext(ext: &str) -> String {
    ext.trim().trim_start_matches('.').to_ascii_lowercase()
}

/// Resolves `executable` strictly inside `plugin_dir`, rejecting relative path traversal (`..`),
/// symlinks escaping the plugin folder, and arbitrary absolute paths outside `plugin_dir`.
fn resolve_executable(plugin_dir: &Path, executable: &str) -> Option<PathBuf> {
    let trimmed = executable.trim();
    if trimmed.is_empty() {
        return None;
    }
    let rel = Path::new(trimmed);
    let candidate = if rel.is_absolute() {
        rel.to_path_buf()
    } else {
        if rel
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
        {
            return None;
        }
        plugin_dir.join(rel)
    };
    if !candidate.is_file() {
        return None;
    }
    let canon_dir = std::fs::canonicalize(plugin_dir).ok()?;
    let canon_exe = std::fs::canonicalize(&candidate).ok()?;
    canon_exe.starts_with(&canon_dir).then_some(candidate)
}

/// Loads and validates a single `<dir>/plugin.json`.
pub(crate) fn load_manifest_from_dir(dir: &Path) -> Option<PluginEntry> {
    let manifest_path = dir.join("plugin.json");
    let raw = std::fs::read_to_string(&manifest_path).ok()?;
    let mut manifest: PluginManifest = serde_json::from_str(&raw).ok()?;
    if manifest.schema != MANIFEST_SCHEMA {
        log::info!(
            "preview plugin at {} skipped: unsupported schema {}",
            dir.display(),
            manifest.schema
        );
        return None;
    }
    manifest.id = manifest.id.trim().to_owned();
    if manifest.id.is_empty() {
        return None;
    }
    if manifest.name.trim().is_empty() {
        manifest.name.clone_from(&manifest.id);
    }
    let exe_path = resolve_executable(dir, &manifest.executable)?;
    manifest.extensions = manifest
        .extensions
        .iter()
        .map(|e| normalize_ext(e))
        .filter(|e| !e.is_empty())
        .collect();
    manifest.extensions.sort();
    manifest.extensions.dedup();
    Some(PluginEntry {
        dir: dir.to_path_buf(),
        exe_path,
        manifest,
    })
}

/// Scans a single plugins root directory (`<root>/<subdir>/plugin.json`).
pub(crate) fn discover_in_dir(root: &Path) -> Vec<PluginEntry> {
    let Ok(read) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for entry in read.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if let Some(plugin) = load_manifest_from_dir(&path) {
            entries.push(plugin);
        }
    }
    entries.sort_by(|a, b| {
        a.manifest
            .name
            .to_ascii_lowercase()
            .cmp(&b.manifest.name.to_ascii_lowercase())
            .then_with(|| a.manifest.id.cmp(&b.manifest.id))
    });
    entries
}

/// Collects a lightweight mtime fingerprint for all plugin roots and their `plugin.json` files.
fn roots_fingerprint(roots: &[PathBuf]) -> Vec<(PathBuf, Option<SystemTime>)> {
    let mut fp = Vec::new();
    for root in roots {
        let root_mtime = std::fs::metadata(root).and_then(|m| m.modified()).ok();
        fp.push((root.clone(), root_mtime));
        let Ok(read) = std::fs::read_dir(root) else {
            continue;
        };
        let mut sub_manifests = Vec::new();
        for item in read.flatten() {
            let p = item.path().join("plugin.json");
            if let Ok(meta) = std::fs::metadata(&p) {
                sub_manifests.push((p, meta.modified().ok()));
            }
        }
        sub_manifests.sort_by(|a, b| a.0.cmp(&b.0));
        fp.extend(sub_manifests);
    }
    fp
}

/// Discovers all valid preview plugins across Arke's plugin roots, caching the result and
/// automatically refreshing whenever a `plugin.json` or plugins folder changes on disk.
pub(crate) fn discover_plugins() -> Vec<PluginEntry> {
    let roots = plugin_roots();
    if roots.is_empty() {
        return Vec::new();
    }
    {
        let cache = MANIFEST_CACHE.lock();
        if cache
            .checked_at
            .is_some_and(|t| t.elapsed() < MANIFEST_RECHECK)
        {
            return cache.entries.clone();
        }
    }
    let fp = roots_fingerprint(&roots);
    {
        let mut cache = MANIFEST_CACHE.lock();
        if cache.checked_at.is_some() && cache.fingerprint == fp {
            cache.checked_at = Some(Instant::now());
            return cache.entries.clone();
        }
    }
    let mut seen_ids = std::collections::HashSet::new();
    let mut merged = Vec::new();
    for root in &roots {
        for entry in discover_in_dir(root) {
            if seen_ids.insert(entry.manifest.id.clone()) {
                merged.push(entry);
            }
        }
    }
    merged.sort_by(|a, b| {
        a.manifest
            .name
            .to_ascii_lowercase()
            .cmp(&b.manifest.name.to_ascii_lowercase())
            .then_with(|| a.manifest.id.cmp(&b.manifest.id))
    });
    let mut cache = MANIFEST_CACHE.lock();
    cache.checked_at = Some(Instant::now());
    cache.fingerprint = fp;
    cache.entries.clone_from(&merged);
    drop(cache);

    // Stop any running workers whose plugin was disabled or uninstalled since last discovery.
    let active_ids: std::collections::HashSet<&str> = merged
        .iter()
        .filter(|e| e.manifest.enabled)
        .map(|e| e.manifest.id.as_str())
        .collect();
    let mut stale_slots: Vec<std::sync::Arc<Mutex<WorkerSlot>>> = Vec::new();
    POOL.lock().retain(|id, slot| {
        if active_ids.contains(id.as_str()) {
            true
        } else {
            stale_slots.push(std::sync::Arc::clone(slot));
            false
        }
    });
    for slot in stale_slots {
        slot.lock().worker = None;
    }
    merged
}

/// Forces the next [`discover_plugins`] call to re-read disk immediately (used by Settings UI).
pub(crate) fn invalidate_cache() {
    MANIFEST_CACHE.lock().checked_at = None;
}

/// Terminates all pooled plugin worker processes cleanly (called before app exit and uninstall).
pub(crate) fn shutdown_all_workers() {
    let slots: Vec<std::sync::Arc<Mutex<WorkerSlot>>> = {
        let mut pool = POOL.lock();
        pool.drain().map(|(_, slot)| slot).collect()
    };
    for slot in slots {
        slot.lock().worker = None;
    }
}

/// Frees cached manifests and terminates idle (or all, when `drop_all_workers` is true) plugin
/// worker processes off the UI thread (called by `droppable::drop_all` on tray / low memory).
pub(crate) fn drop_caches(drop_all_workers: bool) {
    {
        let mut cache = MANIFEST_CACHE.lock();
        cache.checked_at = None;
        cache.fingerprint.clear();
        cache.entries.clear();
        cache.entries.shrink_to_fit();
    }
    arke_platform::spawn_thread("plugin-cache-drop", move || {
        const IDLE_LIMIT: Duration = Duration::from_secs(30);
        if drop_all_workers {
            shutdown_all_workers();
            return;
        }
        let slots: Vec<std::sync::Arc<Mutex<WorkerSlot>>> =
            POOL.lock().values().map(std::sync::Arc::clone).collect();
        for slot in slots {
            let mut guard = slot.lock();
            if guard
                .last_used
                .is_none_or(|used| used.elapsed() >= IDLE_LIMIT)
            {
                guard.worker = None;
            }
        }
    });
}

/// Zero-I/O check against already-discovered plugin manifests (safe on the UI thread, e.g. Quick
/// Look loading placeholder backdrop).
pub(crate) fn cached_handles_extension(ext: &str) -> bool {
    let needle = normalize_ext(ext);
    if needle.is_empty() {
        return false;
    }
    MANIFEST_CACHE
        .lock()
        .entries
        .iter()
        .any(|p| p.handles_extension(&needle))
}

/// Finds the first enabled plugin claiming `ext`.
pub(crate) fn find_plugin_for_extension(ext: &str) -> Option<PluginEntry> {
    let needle = normalize_ext(ext);
    if needle.is_empty() {
        return None;
    }
    discover_plugins()
        .into_iter()
        .find(|p| p.handles_extension(&needle))
}

/// Finds an installed plugin by its manifest `id`.
pub(crate) fn find_plugin_by_id(id: &str) -> Option<PluginEntry> {
    discover_plugins()
        .into_iter()
        .find(|p| p.manifest.id == id && p.manifest.enabled)
}

/// Launches the plugin's standalone companion GUI (no worker arguments).
pub(crate) fn launch_plugin_gui(entry: &PluginEntry) -> std::io::Result<()> {
    let mut cmd = Command::new(&entry.exe_path);
    cmd.current_dir(&entry.dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn().map(|_| ())
}

/// Renders a preview for `path` (page `page`, capped to `max_side`) using whichever enabled plugin
/// claims its file extension. Returns `None` if no plugin claims the extension or rendering fails.
pub(crate) fn render_preview(path: &Path, page: u32, max_side: u32) -> Option<PluginRender> {
    let ext = path.extension()?.to_str()?;
    let entry = find_plugin_for_extension(ext)?;
    render_with_entry(&entry, path, page, max_side)
}

/// Renders a specific page of `path` using the already-chosen plugin `plugin_id`.
pub(crate) fn render_preview_by_id(
    plugin_id: &str,
    path: &Path,
    page: u32,
    max_side: u32,
) -> Option<PluginRender> {
    let entry = find_plugin_by_id(plugin_id)?;
    render_with_entry(&entry, path, page, max_side)
}

/// Renders `path` using a specific [`PluginEntry`] (also callable directly in tests).
pub(crate) fn render_with_entry(
    entry: &PluginEntry,
    path: &Path,
    page: u32,
    max_side: u32,
) -> Option<PluginRender> {
    let slot = {
        let mut pool = POOL.lock();
        std::sync::Arc::clone(
            pool.entry(entry.manifest.id.clone())
                .or_insert_with(|| std::sync::Arc::new(Mutex::new(WorkerSlot::default()))),
        )
    };
    let effective_side = entry.manifest.max_side.unwrap_or(max_side).clamp(256, 3200);
    let reply = {
        let mut guard = slot.lock();
        guard.last_used = Some(Instant::now());
        let res = exchange(&mut guard, entry, path, page, effective_side);
        drop(guard);
        res?
    };
    decode_reply(entry, reply)
}

fn decode_reply(entry: &PluginEntry, reply: RenderResponse) -> Option<PluginRender> {
    if !reply.ok {
        if let Some(err) = reply.error {
            log::info!(
                "preview plugin '{}' declined {}: {err}",
                entry.manifest.id,
                reply.id
            );
        }
        return None;
    }
    let b64 = reply.png_base64?;
    let png_bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.as_bytes())
        .ok()?;
    // Enforce decode dimensions & allocation caps before decompressing PNG pixels (zip-bomb guard).
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODED_SIDE);
    limits.max_image_height = Some(MAX_DECODED_SIDE);
    limits.max_alloc = Some(64 * 1024 * 1024);
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(&png_bytes), image::ImageFormat::Png);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 || width > MAX_DECODED_SIDE || height > MAX_DECODED_SIDE {
        return None;
    }
    let pages = reply.pages.max(1);
    let page = reply.page.min(pages - 1);
    // Keep metadata keys/values clean and bounded so a noisy plugin can't bloat Details.
    let meta = reply
        .meta
        .into_iter()
        .filter(|(k, v)| !k.trim().is_empty() && !v.trim().is_empty())
        .take(12)
        .collect();
    let _ = (reply.width, reply.height);
    Some(PluginRender {
        image: Thumbnail {
            width,
            height,
            rgba: rgba.into_raw(),
        },
        page,
        pages,
        meta,
        plugin_id: entry.manifest.id.clone(),
        plugin_name: entry.manifest.name.clone(),
    })
}

fn spawn_worker(entry: &PluginEntry) -> std::io::Result<WorkerProcess> {
    let mut command = Command::new(&entry.exe_path);
    command
        .args(&entry.manifest.args)
        .current_dir(&entry.dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    let mut child = crate::platform::sys::start_background_helper(&mut command)?;
    #[cfg(not(windows))]
    let mut child = crate::platform::sys::without_console(&mut command).spawn()?;
    crate::platform::sys::end_with_arke(&child);
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        return Err(std::io::Error::other("no pipes to preview plugin"));
    };
    let (tx, replies) = flume::bounded::<RenderResponse>(32);
    let plugin_id = entry.manifest.id.clone();
    let name = format!("plugin-read-{plugin_id}");
    std::thread::Builder::new().name(name).spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let read = (&mut reader)
                .take((MAX_REPLY_BYTES + 1) as u64)
                .read_until(b'\n', &mut buf);
            match read {
                Ok(0) | Err(_) => break,
                Ok(n) if n > MAX_REPLY_BYTES => {
                    log::warn!(
                        "preview plugin '{plugin_id}' exceeded max reply size ({MAX_REPLY_BYTES} bytes); dropping worker"
                    );
                    break;
                }
                Ok(_) => {
                    if let Ok(line) = std::str::from_utf8(&buf)
                        && let Ok(reply) = serde_json::from_str::<RenderResponse>(line.trim())
                        && tx.send(reply).is_err()
                    {
                        break;
                    }
                }
            }
        }
    })?;
    Ok(WorkerProcess {
        child,
        stdin,
        replies,
        exe_path: entry.exe_path.clone(),
        args: entry.manifest.args.clone(),
    })
}

fn exchange(
    slot: &mut WorkerSlot,
    entry: &PluginEntry,
    path: &Path,
    page: u32,
    max_side: u32,
) -> Option<RenderResponse> {
    // Restart worker if the user updated the plugin's exe path or args in `plugin.json`.
    if let Some(worker) = slot.worker.as_ref()
        && (worker.exe_path != entry.exe_path || worker.args != entry.manifest.args)
    {
        slot.worker = None;
    }
    for attempt in 0..2 {
        if slot.worker.is_none() {
            if slot.blocked_until.is_some_and(|t| Instant::now() < t) {
                return None;
            }
            match spawn_worker(entry) {
                Ok(worker) => {
                    slot.blocked_until = None;
                    slot.worker = Some(worker);
                }
                Err(err) => {
                    log::warn!(
                        "preview plugin '{}' failed to start ({}): {err}",
                        entry.manifest.id,
                        entry.exe_path.display()
                    );
                    slot.blocked_until = Some(Instant::now() + SPAWN_COOLDOWN);
                    return None;
                }
            }
        }
        slot.next_id += 1;
        let id = slot.next_id;
        let line = serde_json::to_string(&RenderRequest {
            id,
            op: "render",
            path,
            page,
            max_side,
        })
        .ok()?;
        let Some(worker) = slot.worker.as_mut() else {
            continue;
        };
        if writeln!(worker.stdin, "{line}")
            .and_then(|()| worker.stdin.flush())
            .is_err()
        {
            slot.worker = None;
            continue;
        }
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                log::warn!(
                    "preview plugin '{}' timed out after {} ms on {}",
                    entry.manifest.id,
                    TIMEOUT.as_millis(),
                    path.display()
                );
                slot.worker = None;
                return None;
            };
            match worker.replies.recv_timeout(remaining) {
                Ok(reply) if reply.id == id => return Some(reply),
                Ok(_) => {}
                Err(flume::RecvTimeoutError::Timeout) => {
                    log::warn!(
                        "preview plugin '{}' timed out after {} ms on {}",
                        entry.manifest.id,
                        TIMEOUT.as_millis(),
                        path.display()
                    );
                    slot.worker = None;
                    return None;
                }
                Err(flume::RecvTimeoutError::Disconnected) => {
                    log::info!(
                        "preview plugin '{}' exited on {} (try {})",
                        entry.manifest.id,
                        path.display(),
                        attempt + 1
                    );
                    slot.worker = None;
                    break;
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_png_base64() -> String {
        let img = image::RgbaImage::from_pixel(4, 3, image::Rgba([20, 120, 220, 255]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn manifest_discovery_normalizes_and_validates() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("design-preview");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        let exe = plugin_dir.join("worker.exe");
        std::fs::write(&exe, b"stub").unwrap();
        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{
                "schema": 1,
                "id": "design-preview",
                "name": "Arke Design Preview",
                "version": "1.0.0",
                "executable": "worker.exe",
                "args": ["--serve"],
                "enabled": true,
                "extensions": [".PSD", "cdr", "PSD", " .ai "],
                "max_side": 1600
            }"#,
        )
        .unwrap();

        let found = discover_in_dir(dir.path());
        assert_eq!(found.len(), 1);
        let p = &found[0];
        assert_eq!(p.manifest.id, "design-preview");
        assert_eq!(p.manifest.extensions, vec!["ai", "cdr", "psd"]);
        assert!(p.handles_extension("PSD"));
        assert!(p.handles_extension(".cdr"));
        assert!(!p.handles_extension("png"));
    }

    #[test]
    fn manifest_rejects_parent_traversal_and_bad_schema() {
        let dir = tempfile::tempdir().unwrap();
        let bad_trav = dir.path().join("trav");
        std::fs::create_dir_all(&bad_trav).unwrap();
        std::fs::write(dir.path().join("escape.exe"), b"stub").unwrap();
        std::fs::write(
            bad_trav.join("plugin.json"),
            r#"{"schema":1,"id":"trav","name":"Bad","executable":"../escape.exe","extensions":["cdr"]}"#,
        )
        .unwrap();

        let bad_schema = dir.path().join("schema");
        std::fs::create_dir_all(&bad_schema).unwrap();
        std::fs::write(bad_schema.join("w.exe"), b"stub").unwrap();
        std::fs::write(
            bad_schema.join("plugin.json"),
            r#"{"schema":99,"id":"old","name":"Old","executable":"w.exe","extensions":["cdr"]}"#,
        )
        .unwrap();

        let bad_abs = dir.path().join("abs");
        std::fs::create_dir_all(&bad_abs).unwrap();
        let outside = dir.path().join("outside.exe");
        std::fs::write(&outside, b"stub").unwrap();
        std::fs::write(
            bad_abs.join("plugin.json"),
            serde_json::json!({
                "schema": 1,
                "id": "abs",
                "name": "Abs",
                "executable": outside.to_string_lossy(),
                "extensions": ["cdr"]
            })
            .to_string(),
        )
        .unwrap();

        assert!(discover_in_dir(dir.path()).is_empty());
    }

    #[test]
    fn decode_reply_decodes_png_and_clamps_page_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let entry = PluginEntry {
            dir: dir.path().to_path_buf(),
            exe_path: dir.path().join("worker.exe"),
            manifest: PluginManifest {
                schema: MANIFEST_SCHEMA,
                id: "test-plugin".into(),
                name: "Test Plugin".into(),
                version: "1.0.0".into(),
                executable: "worker.exe".into(),
                args: vec!["--serve".into()],
                enabled: true,
                extensions: vec!["cdr".into()],
                max_side: None,
            },
        };
        let reply = RenderResponse {
            id: 1,
            ok: true,
            width: 4,
            height: 3,
            page: 5,
            pages: 3,
            png_base64: Some(sample_png_base64()),
            meta: vec![
                ("Format".into(), "CorelDRAW".into()),
                (String::new(), "ignored".into()),
            ],
            error: None,
        };
        let rendered = decode_reply(&entry, reply).expect("valid reply");
        assert_eq!(rendered.image.width, 4);
        assert_eq!(rendered.image.height, 3);
        assert_eq!(rendered.page, 2, "page clamped to pages - 1");
        assert_eq!(rendered.pages, 3);
        assert_eq!(rendered.meta, vec![("Format".into(), "CorelDRAW".into())]);
    }
}
