// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Paste with no files on the clipboard (#675): a picture becomes a `.png` and text a UTF-8
//! `.txt` in the folder shown, named after the date and time. What is made here is only the
//! name and the bytes; the file is created like any new file (`ops/clipboard.rs`).

use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::shell::{ClipboardData, Shell, ShellError};

/// The new file the clipboard's picture or text becomes: its name (free among `existing`, the
/// lowercase names listed in the folder; numbered like a new text document when taken) and its
/// bytes. `word` is the name's first word ("Pasted"). Reads the clipboard and encodes the
/// picture: background thread.
pub(super) fn pasted_file(
    shell: &dyn Shell,
    word: &str,
    existing: &HashSet<String>,
) -> Result<(String, Vec<u8>), ShellError> {
    let data = shell.clipboard_data()?.ok_or(ShellError::ClipboardEmpty)?;
    let stamped = stamp(shell);
    let (stem, ext, bytes) = match data {
        ClipboardData::Png(png) => (format!("{word} {stamped}"), "png", trim_png(png)),
        ClipboardData::Dib(dib) => (
            format!("{word} {stamped}"),
            "png",
            png_of_dib(&dib).ok_or(ShellError::ClipboardEmpty)?,
        ),
        ClipboardData::Text(text) => classify_pasted_text(text, word, &stamped),
    };
    let name = arke_core::path::unique_file_name(&stem, ext, |n| existing.contains(n));
    Ok((name, bytes))
}

/// What an SVG declares as its XML namespace; without it browsers/viewers don't treat it as SVG.
const SVG_NS: &str = "http://www.w3.org/2000/svg";

/// Classifies pasted text as a `.url` shortcut, `.html`, `.svg`, `.xml`, `.json`, or plain `.txt`.
fn classify_pasted_text(
    text: String,
    word: &str,
    stamped: &str,
) -> (String, &'static str, Vec<u8>) {
    if let Some((site, link)) = internet_shortcut_of(&text) {
        let content = format!("[InternetShortcut]\r\nURL={link}\r\n");
        return (site, "url", content.into_bytes());
    }
    let ext = text_extension(&text);
    (format!("{word} {stamped}"), ext, text.into_bytes())
}

/// If `text` is a single `http://` or `https://` web address, returns `(safe_site_stem, trimmed_url)`.
fn internet_shortcut_of(text: &str) -> Option<(String, &str)> {
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.contains(char::is_whitespace)
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7F)
    {
        return None;
    }
    let (scheme, rest) = trimmed.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    // Reject embedded credentials (`user:pass@host`) and empty authorities.
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next()?
    } else {
        authority.split(':').next()?
    };
    let host = host.strip_prefix("www.").unwrap_or(host);
    // Require a valid domain or IP (must contain a dot or IPv6 colon) and no illegal file chars.
    if host.is_empty()
        || (!host.contains('.') && !host.contains(':'))
        || host.starts_with('.')
        || host.ends_with('.')
    {
        return None;
    }
    let stem = host.replace(':', "-");
    if arke_core::path::validate_file_name(&format!("{stem}.url")).is_err() {
        return None;
    }
    Some((stem, trimmed))
}

/// Detects structured clipboard text (`html`, `svg`, `xml`, `json`), defaulting to `txt`.
fn text_extension(text: &str) -> &'static str {
    let trimmed = text.trim();
    let opens = |tag: &str| {
        trimmed
            .get(..tag.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(tag))
            && trimmed[tag.len()..]
                .chars()
                .next()
                .is_some_and(|next| next == '>' || next.is_whitespace())
    };
    let ends_tag = trimmed.ends_with('>');
    let is_xml = ends_tag && opens("<?xml");
    if ends_tag && (opens("<!doctype html") || opens("<html")) {
        let lower = trimmed.to_ascii_lowercase();
        if !lower.contains("<html") || lower.contains("</html") {
            return "html";
        }
    }
    if (is_xml || opens("<svg"))
        && trimmed
            .get(trimmed.len().saturating_sub(6)..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case("</svg>"))
        && trimmed.contains(SVG_NS)
    {
        return "svg";
    }
    if is_xml {
        return "xml";
    }
    if trimmed.starts_with(['{', '['])
        && trimmed.contains('"')
        && serde_json::from_str::<serde::de::IgnoredAny>(trimmed).is_ok()
    {
        return "json";
    }
    "txt"
}

/// The date and time now, as a file name has it ("2026-12-06 153012"): local time where the
/// system can tell it, otherwise UTC.
fn stamp(shell: &dyn Shell) -> String {
    let now = SystemTime::now();
    let [y, mo, d, h, mi, s] = shell.local_parts(now).unwrap_or_else(|| utc_parts(now));
    format!("{y:04}-{mo:02}-{d:02} {h:02}{mi:02}{s:02}")
}

/// `[year, month, day, hour, minute, second]` of a time in UTC.
fn utc_parts(time: SystemTime) -> [u16; 6] {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (y, m, d) = arke_core::time::civil_from_days(i64::try_from(secs / 86_400).unwrap_or(0));
    let part = |n: i64| u16::try_from(n).unwrap_or(0);
    let day_secs = secs % 86_400;
    [
        part(y),
        part(m),
        part(d),
        part(i64::try_from(day_secs / 3_600).unwrap_or(0)),
        part(i64::try_from(day_secs % 3_600 / 60).unwrap_or(0)),
        part(i64::try_from(day_secs % 60).unwrap_or(0)),
    ]
}

/// A PNG without what a program's memory block has after it (the block can be larger than the
/// file): cut after the `IEND` chunk and its checksum.
fn trim_png(mut png: Vec<u8>) -> Vec<u8> {
    if let Some(at) = png.windows(4).rposition(|w| w == b"IEND") {
        // The chunk's name, then its 4-byte checksum.
        png.truncate((at + 8).min(png.len()));
    }
    png
}

/// A device-independent bitmap, as a PNG; `None` when it can't be read.
fn png_of_dib(dib: &[u8]) -> Option<Vec<u8>> {
    let bmp = bmp_of_dib(dib)?;
    let decoded = arke_core::thumbs::load_image(&bmp, image::ImageFormat::Bmp).ok()?;
    let mut rgba = decoded.to_rgba8();
    // A 32-bit bitmap without a stated alpha channel has zeros there: it is opaque.
    if rgba.pixels().all(|p| p.0[3] == 0) {
        for p in rgba.pixels_mut() {
            p.0[3] = 255;
        }
    }
    arke_core::thumbs::to_png(&rgba).ok()
}

/// The bytes of a `.bmp` file holding this bitmap: its file header, then the bitmap as it is.
fn bmp_of_dib(dib: &[u8]) -> Option<Vec<u8>> {
    let word = |at: usize| Some(u32::from_le_bytes(dib.get(at..at + 4)?.try_into().ok()?));
    let header = word(0)?;
    // The old 12-byte header has no compression or color count to read.
    if header < 40 {
        return None;
    }
    let bits = u16::from_le_bytes(dib.get(14..16)?.try_into().ok()?);
    let compression = word(16)?;
    let used = word(32)?;
    // Channel masks sit after a plain header for these two kinds of compression.
    let masks = match (header, compression) {
        (40, 3) => 12,
        (40, 6) => 16,
        _ => 0,
    };
    let colors = if bits <= 8 && used == 0 {
        1u64 << bits
    } else {
        u64::from(used)
    };
    let offset = 14 + u64::from(header) + masks + colors * 4;
    let mut bmp = Vec::with_capacity(14 + dib.len());
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&u32::try_from(14 + dib.len()).ok()?.to_le_bytes());
    bmp.extend_from_slice(&[0; 4]);
    bmp.extend_from_slice(&u32::try_from(offset).ok()?.to_le_bytes());
    bmp.extend_from_slice(dib);
    Some(bmp)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1 x 1 pixel 24-bit bitmap, the pixel red (stored as blue, green, red, padding).
    fn red_dib() -> Vec<u8> {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&1i32.to_le_bytes());
        dib.extend_from_slice(&1i32.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&[0; 24]);
        dib.extend_from_slice(&[0, 0, 255, 0]);
        dib
    }

    #[test]
    fn a_bitmap_becomes_a_png_with_the_same_pixels() {
        let png = png_of_dib(&red_dib()).expect("a plain 24-bit bitmap reads");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let back = arke_core::thumbs::load_any_image(&png)
            .expect("the PNG decodes")
            .to_rgba8();
        assert_eq!(back.dimensions(), (1, 1));
        assert_eq!(back.get_pixel(0, 0).0, [255, 0, 0, 255]);
    }

    #[test]
    fn a_bitmap_too_short_to_read_is_refused() {
        assert_eq!(png_of_dib(&[40, 0, 0, 0]), None);
        assert_eq!(png_of_dib(&[]), None);
    }

    #[test]
    fn what_follows_a_pngs_end_chunk_is_cut() {
        let png = png_of_dib(&red_dib()).expect("reads");
        let mut padded = png.clone();
        padded.extend_from_slice(&[0; 6]);
        assert_eq!(trim_png(padded), png);
        // Not a PNG: left alone.
        assert_eq!(trim_png(vec![1, 2, 3]), [1, 2, 3]);
    }

    #[test]
    fn the_time_in_utc_has_the_parts_of_a_date() {
        // 2026-12-06 15:30:12 UTC.
        let time = UNIX_EPOCH + std::time::Duration::from_secs(1_796_571_012);
        assert_eq!(utc_parts(time), [2026, 12, 6, 15, 30, 12]);
    }

    #[test]
    fn smart_paste_classifies_urls_and_structured_formats() {
        let (stem, ext, bytes) = classify_pasted_text(
            "https://www.github.com/hoagio107/Arke".into(),
            "Pasted",
            "2026",
        );
        assert_eq!(stem, "github.com");
        assert_eq!(ext, "url");
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "[InternetShortcut]\r\nURL=https://www.github.com/hoagio107/Arke\r\n"
        );

        // Credentials or whitespace are not turned into .url shortcuts.
        assert_eq!(
            classify_pasted_text("https://user:pass@example.com/".into(), "Pasted", "t").1,
            "txt"
        );
        assert_eq!(
            classify_pasted_text("https://example.com two words".into(), "Pasted", "t").1,
            "txt"
        );

        // JSON, SVG, HTML, XML, and plain text detection.
        assert_eq!(text_extension(r#"{"name": "Foldy", "v": 1}"#), "json");
        assert_eq!(text_extension("[1, 2, 3]"), "txt"); // numbers without quotes stay txt
        assert_eq!(text_extension(r#"{"broken": "#), "txt");
        assert_eq!(
            text_extension(r#"<svg xmlns="http://www.w3.org/2000/svg"><circle r="4"/></svg>"#),
            "svg"
        );
        assert_eq!(
            text_extension("<!DOCTYPE html><html><body>Hi</body></html>"),
            "html"
        );
        assert_eq!(text_extension("<?xml version=\"1.0\"?><root/>"), "xml");
        assert_eq!(text_extension("Hello plain note"), "txt");
    }
}
