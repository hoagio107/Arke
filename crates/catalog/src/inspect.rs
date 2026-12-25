// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Fast media & print inspection helpers (dominant color palette extraction and formatting).

/// Number of quantized RGB555 buckets (`32 × 32 × 32`).
const BUCKET_COUNT: usize = 32 * 32 * 32;

/// Extracts up to `max_colors` visually distinct dominant RGB swatches from an RGBA8888 pixel
/// buffer. Skips transparent pixels and merges perceptually close buckets so designers get a clean
/// copyable palette.
#[must_use]
pub fn extract_palette(rgba: &[u8], width: u32, height: u32, max_colors: usize) -> Vec<[u8; 3]> {
    if max_colors == 0 || width == 0 || height == 0 {
        return Vec::new();
    }
    let w = width as usize;
    let h = height as usize;
    let max_rows = (rgba.len() / 4) / w;
    let rows = h.min(max_rows);
    if rows == 0 {
        return Vec::new();
    }
    // Uniform 2D grid targeting <= ~16,384 samples (avoids horizontal/column aliasing on grids).
    let total = w.saturating_mul(rows);
    let step = if total > 16_384 {
        let ratio = total.div_ceil(16_384);
        let mut s = 1usize;
        while s.saturating_mul(s) < ratio {
            s += 1;
        }
        s
    } else {
        1
    };

    let mut buckets = vec![(0u32, 0u64, 0u64, 0u64); BUCKET_COUNT];
    let mut touched = 0usize;
    let mut y = 0;
    while y < rows {
        let row_offset = y * w;
        let mut x = 0;
        while x < w {
            let base = (row_offset + x) * 4;
            if rgba[base + 3] >= 128 {
                let r = rgba[base];
                let g = rgba[base + 1];
                let b = rgba[base + 2];
                let key = ((usize::from(r >> 3)) << 10)
                    | ((usize::from(g >> 3)) << 5)
                    | usize::from(b >> 3);
                let slot = &mut buckets[key];
                if slot.0 == 0 {
                    touched += 1;
                }
                slot.0 = slot.0.saturating_add(1);
                slot.1 += u64::from(r);
                slot.2 += u64::from(g);
                slot.3 += u64::from(b);
            }
            x += step;
        }
        y += step;
    }
    if touched == 0 {
        return Vec::new();
    }
    let mut ranked: Vec<(u32, [u8; 3])> = Vec::with_capacity(touched);
    for (count, r, g, b) in buckets {
        if count == 0 {
            continue;
        }
        let c = u64::from(count);
        let avg = [
            u8::try_from(r / c).unwrap_or(255),
            u8::try_from(g / c).unwrap_or(255),
            u8::try_from(b / c).unwrap_or(255),
        ];
        ranked.push((count, avg));
    }
    ranked.sort_by_key(|a| std::cmp::Reverse(a.0));

    // Greedy perceptual deduplication (Euclidean RGB distance >= 42).
    let mut picked: Vec<[u8; 3]> = Vec::with_capacity(max_colors);
    for (_, rgb) in ranked {
        if picked.len() >= max_colors {
            break;
        }
        if picked.iter().all(|p| color_dist_sq(*p, rgb) >= 42 * 42) {
            picked.push(rgb);
        }
    }
    picked
}

const fn color_dist_sq(a: [u8; 3], b: [u8; 3]) -> i32 {
    let dr = a[0] as i32 - b[0] as i32;
    let dg = a[1] as i32 - b[1] as i32;
    let db = a[2] as i32 - b[2] as i32;
    dr * dr + dg * dg + db * db
}

/// Formats an RGB swatch as uppercase hex (`#RRGGBB`).
#[must_use]
pub fn format_hex([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_distinct_dominant_swatches_and_skips_transparent() {
        let mut rgba = Vec::new();
        // 60 red, 30 blue, 10 transparent green
        for _ in 0..60 {
            rgba.extend_from_slice(&[220, 20, 30, 255]);
        }
        for _ in 0..30 {
            rgba.extend_from_slice(&[20, 90, 230, 255]);
        }
        for _ in 0..10 {
            rgba.extend_from_slice(&[10, 240, 10, 0]);
        }
        let palette = extract_palette(&rgba, 10, 10, 5);
        assert_eq!(palette.len(), 2);
        assert_eq!(format_hex(palette[0]), "#DC141E");
        assert_eq!(format_hex(palette[1]), "#145AE6");
    }
}
