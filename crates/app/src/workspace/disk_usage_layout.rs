// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Squarified treemap layout (Bruls–Huizing–van Wijk) for [`super::disk_usage_page`].
//!
//! Computes low-aspect-ratio rectangles normalized to `[0.0, 1.0] × [0.0, 1.0]` so GPUI can lay
//! them out with `relative(...)` across arbitrary viewport resizes without relayout loops.

/// Maximum individual tiles displayed before grouping tiny tail entries into one aggregate tile.
pub(super) const MAX_TILES: usize = 72;

/// Minimum share of total bytes required for an entry to get its own tile (0.35%).
const MIN_TILE_SHARE: f64 = 0.0035;

/// Canonical aspect ratio used for squarification (matches a typical wide pane cleanly).
const CANVAS_ASPECT: f64 = 1.6;

/// One weighted item fed into the treemap layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TreemapInput {
    /// Index into the caller's sorted item list.
    pub(super) index: usize,
    /// Size in bytes (must be > 0 to appear).
    pub(super) bytes: u64,
}

/// Whether a laid-out rectangle represents an actual item or an aggregated tail bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TileKind {
    /// Item at `index` in the caller's list.
    Item(usize),
    /// Remaining small items aggregated into a single tile.
    OtherSmall { count: usize },
}

/// One laid-out tile in normalized `[0.0, 1.0]` coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TreemapRect {
    pub(super) kind: TileKind,
    pub(super) bytes: u64,
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) w: f32,
    pub(super) h: f32,
}

/// Groups items (expected descending by bytes) into at most [`MAX_TILES`] individual tiles plus an
/// optional [`TileKind::OtherSmall`] aggregate tile, then computes their squarified layout.
pub(super) fn layout_treemap(items: &[TreemapInput]) -> Vec<TreemapRect> {
    let mut positive: Vec<TreemapInput> = items.iter().copied().filter(|it| it.bytes > 0).collect();
    if positive.is_empty() {
        return Vec::new();
    }
    positive.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.index.cmp(&b.index)));

    let total: u64 = positive.iter().map(|it| it.bytes).sum();
    if total == 0 {
        return Vec::new();
    }

    let mut buckets: Vec<(TileKind, u64)> = Vec::new();
    let mut other_bytes = 0u64;
    let mut other_count = 0usize;

    for (pos, item) in positive.iter().enumerate() {
        let share = (item.bytes as f64) / (total as f64);
        if pos < MAX_TILES && (pos < 8 || share >= MIN_TILE_SHARE) {
            buckets.push((TileKind::Item(item.index), item.bytes));
        } else {
            other_bytes = other_bytes.saturating_add(item.bytes);
            other_count += 1;
        }
    }
    if other_count > 0 && other_bytes > 0 {
        // Keep sorted order so squarification stays well-conditioned.
        let insert_at = buckets
            .iter()
            .position(|&(_, b)| b < other_bytes)
            .unwrap_or(buckets.len());
        buckets.insert(
            insert_at,
            (TileKind::OtherSmall { count: other_count }, other_bytes),
        );
    }

    squarify(&buckets, total)
}

#[derive(Clone, Copy)]
struct BoxF64 {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

fn squarify(buckets: &[(TileKind, u64)], total: u64) -> Vec<TreemapRect> {
    let canvas_w = CANVAS_ASPECT;
    let canvas_h = 1.0_f64;
    let total_area = canvas_w * canvas_h;
    let scale = total_area / (total as f64);

    let mut remaining = BoxF64 {
        x: 0.0,
        y: 0.0,
        w: canvas_w,
        h: canvas_h,
    };
    let mut out = Vec::with_capacity(buckets.len());
    let mut row: Vec<(TileKind, u64, f64)> = Vec::new();
    let mut row_area = 0.0_f64;

    for &(kind, bytes) in buckets {
        let area = (bytes as f64) * scale;
        if area <= 0.0 {
            continue;
        }
        let short_side = remaining.w.min(remaining.h);
        if short_side <= 1e-9 {
            break;
        }
        if row.is_empty() {
            row.push((kind, bytes, area));
            row_area = area;
            continue;
        }
        let current_worst = worst_aspect(&row, row_area, short_side);
        let next_area = row_area + area;
        let next_worst = worst_aspect_with(&row, area, next_area, short_side);
        if next_worst <= current_worst {
            row.push((kind, bytes, area));
            row_area = next_area;
        } else {
            flush_row(&row, row_area, &mut remaining, canvas_w, canvas_h, &mut out);
            row.clear();
            row.push((kind, bytes, area));
            row_area = area;
        }
    }
    if !row.is_empty() {
        flush_row(&row, row_area, &mut remaining, canvas_w, canvas_h, &mut out);
    }
    out
}

fn worst_aspect(row: &[(TileKind, u64, f64)], row_area: f64, side: f64) -> f64 {
    let (Some(first), Some(last)) = (row.first(), row.last()) else {
        return f64::INFINITY;
    };
    let max_a = first.2.max(last.2);
    let min_a = first.2.min(last.2);
    aspect_bound(max_a, min_a, row_area, side)
}

fn worst_aspect_with(row: &[(TileKind, u64, f64)], extra: f64, next_area: f64, side: f64) -> f64 {
    let (Some(first), Some(last)) = (row.first(), row.last()) else {
        return f64::INFINITY;
    };
    let max_a = first.2.max(last.2).max(extra);
    let min_a = first.2.min(last.2).min(extra);
    aspect_bound(max_a, min_a, next_area, side)
}

fn aspect_bound(max_a: f64, min_a: f64, row_area: f64, side: f64) -> f64 {
    if min_a <= 0.0 || row_area <= 0.0 || side <= 0.0 {
        return f64::INFINITY;
    }
    let s2 = side * side;
    let r2 = row_area * row_area;
    ((s2 * max_a) / r2).max(r2 / (s2 * min_a))
}

fn flush_row(
    row: &[(TileKind, u64, f64)],
    row_area: f64,
    rem: &mut BoxF64,
    canvas_w: f64,
    canvas_h: f64,
    out: &mut Vec<TreemapRect>,
) {
    if row.is_empty() || row_area <= 0.0 || rem.w <= 1e-9 || rem.h <= 1e-9 {
        return;
    }
    if rem.w >= rem.h {
        // Lay out a vertical strip along the left edge of `rem`.
        let strip_w = (row_area / rem.h).min(rem.w);
        let mut cursor_y = rem.y;
        let end_y = rem.y + rem.h;
        for (i, &(kind, bytes, area)) in row.iter().enumerate() {
            let item_h = if i + 1 == row.len() {
                (end_y - cursor_y).max(0.0)
            } else {
                (area / strip_w).min((end_y - cursor_y).max(0.0))
            };
            push_norm(
                out,
                kind,
                bytes,
                rem.x / canvas_w,
                cursor_y / canvas_h,
                strip_w / canvas_w,
                item_h / canvas_h,
            );
            cursor_y += item_h;
        }
        rem.x += strip_w;
        rem.w = (rem.w - strip_w).max(0.0);
    } else {
        // Lay out a horizontal strip along the top edge of `rem`.
        let strip_h = (row_area / rem.w).min(rem.h);
        let mut cursor_x = rem.x;
        let end_x = rem.x + rem.w;
        for (i, &(kind, bytes, area)) in row.iter().enumerate() {
            let item_w = if i + 1 == row.len() {
                (end_x - cursor_x).max(0.0)
            } else {
                (area / strip_h).min((end_x - cursor_x).max(0.0))
            };
            push_norm(
                out,
                kind,
                bytes,
                cursor_x / canvas_w,
                rem.y / canvas_h,
                item_w / canvas_w,
                strip_h / canvas_h,
            );
            cursor_x += item_w;
        }
        rem.y += strip_h;
        rem.h = (rem.h - strip_h).max(0.0);
    }
}

fn push_norm(
    out: &mut Vec<TreemapRect>,
    kind: TileKind,
    bytes: u64,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) {
    let x = x.clamp(0.0, 1.0);
    let y = y.clamp(0.0, 1.0);
    let w = w.clamp(0.0, (1.0 - x).max(0.0));
    let h = h.clamp(0.0, (1.0 - y).max(0.0));
    if w > 1e-6 && h > 1e-6 && x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() {
        out.push(TreemapRect {
            kind,
            bytes,
            x: x as f32,
            y: y as f32,
            w: w as f32,
            h: h as f32,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_zero_inputs_produce_empty_layout() {
        assert!(layout_treemap(&[]).is_empty());
        assert!(layout_treemap(&[TreemapInput { index: 0, bytes: 0 }]).is_empty());
    }

    #[test]
    fn single_item_fills_full_unit_square() {
        let rects = layout_treemap(&[TreemapInput {
            index: 3,
            bytes: 4096,
        }]);
        assert_eq!(rects.len(), 1);
        let r = rects[0];
        assert_eq!(r.kind, TileKind::Item(3));
        assert!((r.x - 0.0).abs() < 1e-5);
        assert!((r.y - 0.0).abs() < 1e-5);
        assert!((r.w - 1.0).abs() < 1e-5);
        assert!((r.h - 1.0).abs() < 1e-5);
    }

    #[test]
    fn squarified_areas_partition_unit_square_without_overflow() {
        let inputs: Vec<TreemapInput> = [600u64, 400, 300, 200, 150, 120, 80, 50, 30, 20]
            .into_iter()
            .enumerate()
            .map(|(index, bytes)| TreemapInput { index, bytes })
            .collect();
        let rects = layout_treemap(&inputs);
        assert_eq!(rects.len(), inputs.len());
        let mut area_sum = 0.0_f64;
        for r in &rects {
            assert!(r.x >= 0.0 && r.y >= 0.0);
            assert!(r.w > 0.0 && r.h > 0.0);
            assert!(r.x + r.w <= 1.0001);
            assert!(r.y + r.h <= 1.0001);
            area_sum += f64::from(r.w) * f64::from(r.h);
        }
        assert!(
            (area_sum - 1.0).abs() < 1e-3,
            "total tile area should equal 1.0, got {area_sum}"
        );
    }

    #[test]
    fn many_small_items_aggregate_into_other_small_bucket() {
        let inputs: Vec<TreemapInput> = (0..300)
            .map(|index| TreemapInput {
                index,
                bytes: if index < 5 { 10_000 } else { 10 },
            })
            .collect();
        let rects = layout_treemap(&inputs);
        assert!(rects.len() <= MAX_TILES + 1);
        let other = rects
            .iter()
            .find(|r| matches!(r.kind, TileKind::OtherSmall { .. }))
            .expect("small tail entries should be aggregated");
        assert!(other.bytes > 0);
    }
}
