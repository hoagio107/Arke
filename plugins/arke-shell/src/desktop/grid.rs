//! Pure desktop icon grid layout engine, collision snapping, marquee hit-testing, and atomic
//! `desktop-layout.json` persistence.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use arke_shellguard::paths;

/// Persisted icon position layout filename inside the shell state directory.
pub(crate) const LAYOUT_FILE_NAME: &str = "desktop-layout.json";
const MAX_LAYOUT_BYTES: u64 = 256 * 1024;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Horizontal spacing per desktop grid cell in logical pixels (matches Windows 11 & RustyFiles `75×99`).
pub(crate) const CELL_W: f32 = 80.0;
/// Vertical spacing per desktop grid cell in logical pixels (matches Windows 11 & RustyFiles `75×99`).
pub(crate) const CELL_H: f32 = 98.0;
/// Outer grid inset from the top-left monitor corner in logical pixels.
pub(crate) const GRID_PAD: f32 = 12.0;

/// Integer `(col, row)` coordinate on the desktop grid.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct GridCell {
    /// Zero-based column from the left edge.
    pub(crate) col: u16,
    /// Zero-based row from the top edge.
    pub(crate) row: u16,
}

/// Grid capacity derived from the usable desktop surface dimensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GridMetrics {
    /// Usable column count (`>= 1`).
    pub(crate) cols: u16,
    /// Usable row count (`>= 1`).
    pub(crate) rows: u16,
}

impl GridMetrics {
    /// Computes how many columns and rows fit inside `(surface_w, surface_h)` leaving
    /// `bottom_clearance_px` for the bottom taskbar.
    #[must_use]
    pub(crate) fn from_surface(surface_w: f32, surface_h: f32, bottom_clearance_px: f32) -> Self {
        let usable_w = (surface_w - GRID_PAD * 2.0).max(CELL_W);
        let usable_h = (surface_h - GRID_PAD * 2.0 - bottom_clearance_px).max(CELL_H);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped positive grid counts always fit cleanly in u16"
        )]
        let cols = (usable_w / CELL_W).floor().clamp(1.0, 200.0) as u16;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped positive grid counts always fit cleanly in u16"
        )]
        let rows = (usable_h / CELL_H).floor().clamp(1.0, 200.0) as u16;
        Self { cols, rows }
    }

    /// Converts a grid cell to its top-left `(x, y)` surface coordinate.
    #[must_use]
    pub(crate) fn cell_origin(cell: GridCell) -> (f32, f32) {
        (
            GRID_PAD + f32::from(cell.col) * CELL_W,
            GRID_PAD + f32::from(cell.row) * CELL_H,
        )
    }

    /// Converts a surface point `(x, y)` to the clamped [`GridCell`] under the cursor.
    #[must_use]
    pub(crate) fn cell_at_point(self, x: f32, y: f32) -> GridCell {
        let rel_x = ((x - GRID_PAD) / CELL_W).floor().max(0.0);
        let rel_y = ((y - GRID_PAD) / CELL_H).floor().max(0.0);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to grid bounds (< 200)"
        )]
        let col = (rel_x as u16).min(self.cols.saturating_sub(1));
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to grid bounds (< 200)"
        )]
        let row = (rel_y as u16).min(self.rows.saturating_sub(1));
        GridCell { col, row }
    }
}

/// Persisted mapping from stable item IDs to user-placed grid cells.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DesktopLayout {
    /// Saved custom grid cells keyed by stable desktop item ID.
    #[serde(default)]
    pub(crate) positions: BTreeMap<String, GridCell>,
}

impl DesktopLayout {
    /// Resolves collision-free grid positions for `item_ids` within `metrics`.
    ///
    /// Saved positions that fit inside `metrics` and are unoccupied are preserved; remaining items
    /// fill column-major top-to-bottom (matching Windows Desktop conventions).
    #[must_use]
    pub(crate) fn resolve(
        &self,
        item_ids: &[String],
        metrics: GridMetrics,
    ) -> BTreeMap<String, GridCell> {
        let mut occupied: BTreeSet<GridCell> = BTreeSet::new();
        let mut placed: BTreeMap<String, GridCell> = BTreeMap::new();

        // Pass 1: honor saved positions that are still in-bounds and unique.
        for id in item_ids {
            if let Some(&cell) = self.positions.get(id)
                && cell.col < metrics.cols
                && cell.row < metrics.rows
                && occupied.insert(cell)
            {
                placed.insert(id.clone(), cell);
            }
        }

        // Pass 2: column-major auto-placement for unplaced items.
        for id in item_ids {
            if placed.contains_key(id) {
                continue;
            }
            let cell = first_free_cell(&occupied, metrics);
            occupied.insert(cell);
            placed.insert(id.clone(), cell);
        }

        placed
    }

    /// Moves `id` to `target` (or nearest unoccupied cell if `target` is taken by another item).
    pub(crate) fn move_item(
        &mut self,
        id: &str,
        target: GridCell,
        all_ids: &[String],
        metrics: GridMetrics,
    ) {
        let mut current = self.resolve(all_ids, metrics);
        current.remove(id);
        let occupied: BTreeSet<GridCell> = current.values().copied().collect();
        let chosen = if target.col < metrics.cols
            && target.row < metrics.rows
            && !occupied.contains(&target)
        {
            target
        } else {
            nearest_free_cell(target, &occupied, metrics)
        };
        self.positions.insert(id.to_owned(), chosen);
    }
}

fn first_free_cell(occupied: &BTreeSet<GridCell>, metrics: GridMetrics) -> GridCell {
    for col in 0..metrics.cols {
        for row in 0..metrics.rows {
            let c = GridCell { col, row };
            if !occupied.contains(&c) {
                return c;
            }
        }
    }
    GridCell {
        col: metrics.cols.saturating_sub(1),
        row: metrics.rows.saturating_sub(1),
    }
}

fn nearest_free_cell(
    desired: GridCell,
    occupied: &BTreeSet<GridCell>,
    metrics: GridMetrics,
) -> GridCell {
    let mut best: Option<(u32, GridCell)> = None;
    for col in 0..metrics.cols {
        for row in 0..metrics.rows {
            let c = GridCell { col, row };
            if occupied.contains(&c) {
                continue;
            }
            let dx = u32::from(col.abs_diff(desired.col));
            let dy = u32::from(row.abs_diff(desired.row));
            let dist = dx * dx + dy * dy;
            if best.is_none_or(|(b_dist, _)| dist < b_dist) {
                best = Some((dist, c));
            }
        }
    }
    best.map_or_else(|| first_free_cell(occupied, metrics), |(_, c)| c)
}

/// Returns the IDs of all items whose cell rectangle intersects the marquee `(x0, y0)..(x1, y1)`.
#[must_use]
pub(crate) fn items_in_marquee(
    placed: &BTreeMap<String, GridCell>,
    start: (f32, f32),
    end: (f32, f32),
) -> BTreeSet<String> {
    let min_x = start.0.min(end.0);
    let max_x = start.0.max(end.0);
    let min_y = start.1.min(end.1);
    let max_y = start.1.max(end.1);

    let mut selected = BTreeSet::new();
    for (id, &cell) in placed {
        let (cx, cy) = GridMetrics::cell_origin(cell);
        let right = cx + CELL_W - 6.0;
        let bottom = cy + CELL_H - 6.0;
        if right >= min_x && cx <= max_x && bottom >= min_y && cy <= max_y {
            selected.insert(id.clone());
        }
    }
    selected
}

/// Default path for `desktop-layout.json`.
#[must_use]
pub(crate) fn layout_path() -> Option<PathBuf> {
    paths::state_dir().map(|d| d.join(LAYOUT_FILE_NAME))
}

/// Loads `desktop-layout.json`, returning an empty layout if missing or corrupt.
#[must_use]
pub(crate) fn load_from(path: &Path) -> DesktopLayout {
    use std::io::Read as _;
    let Ok(file) = std::fs::File::open(path) else {
        return DesktopLayout::default();
    };
    let mut raw = Vec::new();
    if file
        .take(MAX_LAYOUT_BYTES + 1)
        .read_to_end(&mut raw)
        .is_err()
    {
        return DesktopLayout::default();
    }
    if raw.len() as u64 > MAX_LAYOUT_BYTES {
        return DesktopLayout::default();
    }
    serde_json::from_slice(&raw).unwrap_or_default()
}

/// Atomically persists `desktop-layout.json`.
pub(crate) fn save_to(path: &Path, layout: &DesktopLayout) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(layout)
        .map_err(|e| io::Error::other(format!("serialize desktop-layout: {e}")))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".desktop-layout.{}-{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, &bytes)?;
    if let Err(first_err) = std::fs::rename(&tmp, path) {
        if path.exists()
            && std::fs::remove_file(path).is_ok()
            && std::fs::rename(&tmp, path).is_ok()
        {
            return Ok(());
        }
        let _ = std::fs::remove_file(&tmp);
        return Err(first_err);
    }
    Ok(())
}

/// Loads `desktop-layout.json` from the default shell directory.
#[must_use]
pub(crate) fn load() -> DesktopLayout {
    layout_path().map_or_else(DesktopLayout::default, |p| load_from(&p))
}

/// Saves `desktop-layout.json` to the default shell directory.
pub(crate) fn save(layout: &DesktopLayout) -> io::Result<()> {
    let Some(path) = layout_path() else {
        return Ok(());
    };
    save_to(&path, layout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_major_layout_collision_snapping_and_marquee_selection() {
        let metrics = GridMetrics::from_surface(1920.0, 1080.0, 44.0);
        assert!(metrics.cols >= 20);
        assert!(metrics.rows >= 9);

        let ids = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        let mut layout = DesktopLayout::default();
        let placed = layout.resolve(&ids, metrics);
        assert_eq!(placed["a"], GridCell { col: 0, row: 0 });
        assert_eq!(placed["b"], GridCell { col: 0, row: 1 });
        assert_eq!(placed["c"], GridCell { col: 0, row: 2 });

        // Moving "c" onto occupied (0, 0) snaps to nearest free cell (1, 0) or (0, 2).
        layout.move_item("c", GridCell { col: 0, row: 0 }, &ids, metrics);
        let moved = layout.resolve(&ids, metrics);
        assert_ne!(moved["c"], GridCell { col: 0, row: 0 });
        assert_ne!(moved["c"], GridCell { col: 0, row: 1 });

        // Marquee over first two rows of column 0 hits "a" and "b".
        let hit = items_in_marquee(&placed, (10.0, 10.0), (90.0, 150.0));
        assert!(hit.contains("a"));
        assert!(hit.contains("b"));
        assert!(!hit.contains("c"));
    }

    #[test]
    fn desktop_layout_round_trips_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LAYOUT_FILE_NAME);
        let mut layout = DesktopLayout::default();
        layout
            .positions
            .insert("this-pc".to_owned(), GridCell { col: 0, row: 0 });
        layout
            .positions
            .insert("notes.txt".to_owned(), GridCell { col: 3, row: 2 });
        save_to(&path, &layout).unwrap();
        assert_eq!(load_from(&path), layout);
    }
}
