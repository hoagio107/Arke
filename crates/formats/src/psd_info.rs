// Copyright (C) 2026 hoagio107 (Arke Fork)
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Photoshop (`PSD` / `PSB`) 26-byte header metadata parser for Arke's print/design inspector.

use std::io::Read;

/// Canvas dimensions, bit depth, channel count, and color mode read from a 26-byte Photoshop
/// (`PSD` / `PSB`) header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PsdInfo {
    /// Canvas width in pixels.
    pub width: u32,
    /// Canvas height in pixels.
    pub height: u32,
    /// Bits per channel (1, 8, 16, or 32).
    pub depth: u16,
    /// Number of channels.
    pub channels: u16,
    /// Color mode label (`RGB`, `CMYK`, `Grayscale`, `Lab`, `Indexed`, `Bitmap`, `Duotone`,
    /// `Multichannel`).
    pub color_mode: &'static str,
}

impl PsdInfo {
    /// Human-readable color mode summary, e.g. `CMYK · 8-bit · 4 ch`.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "{} · {}-bit · {} ch",
            self.color_mode, self.depth, self.channels
        )
    }
}

/// Reads canvas metadata from the first 26 bytes of a Photoshop (`PSD` / `PSB`) stream.
pub fn psd_info(r: &mut impl Read) -> Option<PsdInfo> {
    let mut header = [0u8; 26];
    r.read_exact(&mut header).ok()?;
    if &header[..4] != b"8BPS" || !matches!(u16::from_be_bytes([header[4], header[5]]), 1 | 2) {
        return None;
    }
    let channels = u16::from_be_bytes([header[12], header[13]]);
    let height = u32::from_be_bytes([header[14], header[15], header[16], header[17]]);
    let width = u32::from_be_bytes([header[18], header[19], header[20], header[21]]);
    let depth = u16::from_be_bytes([header[22], header[23]]);
    let color_mode = match u16::from_be_bytes([header[24], header[25]]) {
        0 => "Bitmap",
        1 => "Grayscale",
        2 => "Indexed",
        3 => "RGB",
        4 => "CMYK",
        7 => "Multichannel",
        8 => "Duotone",
        9 => "Lab",
        _ => "Unknown",
    };
    if width == 0 || height == 0 {
        return None;
    }
    Some(PsdInfo {
        width,
        height,
        depth,
        channels,
        color_mode,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psd_info_reads_dimensions_depth_and_color_mode() {
        let mut cmyk = Vec::new();
        cmyk.extend_from_slice(b"8BPS");
        cmyk.extend_from_slice(&1u16.to_be_bytes()); // PSD v1
        cmyk.extend_from_slice(&[0u8; 6]);
        cmyk.extend_from_slice(&4u16.to_be_bytes()); // 4 channels
        cmyk.extend_from_slice(&2480u32.to_be_bytes()); // height
        cmyk.extend_from_slice(&3508u32.to_be_bytes()); // width
        cmyk.extend_from_slice(&8u16.to_be_bytes()); // 8-bit
        cmyk.extend_from_slice(&4u16.to_be_bytes()); // CMYK
        let info = psd_info(&mut std::io::Cursor::new(&cmyk)).expect("valid PSD header");
        assert_eq!(info.width, 3508);
        assert_eq!(info.height, 2480);
        assert_eq!(info.depth, 8);
        assert_eq!(info.channels, 4);
        assert_eq!(info.color_mode, "CMYK");
        assert_eq!(info.summary(), "CMYK · 8-bit · 4 ch");

        // Non-PSD data returns None.
        assert_eq!(psd_info(&mut std::io::Cursor::new(b"not a psd file")), None);
    }
}
