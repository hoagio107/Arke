//! Off-UI-thread Windows desktop wallpaper loader with strict `image::Limits` bounds and
//! RGBA->BGRA conversion for GPUI `RenderImage`.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::RenderImage;
use image::imageops::FilterType;
use image::{ImageReader, Limits, RgbaImage};

/// Hard file-size cap when reading a desktop wallpaper image (32 MiB).
const MAX_WALLPAPER_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// Hard decode memory cap (64 MiB) preventing decompression bombs.
const MAX_DECODE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum decoded dimension kept in GPU VRAM (downscaled if larger).
const MAX_GPU_EDGE: u32 = 2560;

/// Loaded desktop wallpaper ready for GPUI rendering.
pub(crate) struct LoadedWallpaper {
    /// GPU texture handle (must be released via `cx.drop_image` when replaced).
    pub(crate) image: Arc<RenderImage>,
}

/// Queries the active Windows wallpaper path (`SPI_GETDESKWALLPAPER`).
#[must_use]
pub(crate) fn current_wallpaper_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            SPI_GETDESKWALLPAPER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
        };

        let mut buf = [0u16; 1024];
        let cap = u32::try_from(buf.len()).unwrap_or(1024);
        // SAFETY: `buf` is a writable UTF-16 buffer of length `cap`.
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETDESKWALLPAPER,
                cap,
                Some(buf.as_mut_ptr().cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        }
        .is_ok();
        if !ok {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let s = String::from_utf16_lossy(&buf[..end]);
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        let p = PathBuf::from(trimmed);
        p.is_file().then_some(p)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Decodes and optionally downscales `path` into a BGRA `RenderImage` off the UI thread.
#[must_use]
pub(crate) fn load_wallpaper_from_path(path: &Path) -> Option<LoadedWallpaper> {
    use std::io::Read as _;

    let file = std::fs::File::open(path).ok()?;
    let mut raw = Vec::new();
    file.take(MAX_WALLPAPER_FILE_BYTES + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() as u64 > MAX_WALLPAPER_FILE_BYTES {
        return None;
    }

    let mut reader = ImageReader::new(Cursor::new(raw))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);

    let dyn_img = reader.decode().ok()?;
    let rgba = downscale_if_needed(dyn_img.to_rgba8(), MAX_GPU_EDGE);
    let image = rgba_to_bgra_render_image(rgba)?;
    Some(LoadedWallpaper { image })
}

/// Downscales `img` proportionally when either edge exceeds `max_edge`.
#[must_use]
pub(crate) fn downscale_if_needed(img: RgbaImage, max_edge: u32) -> RgbaImage {
    let (w, h) = img.dimensions();
    if w <= max_edge && h <= max_edge {
        return img;
    }
    let scale = f64::from(max_edge) / f64::from(w.max(h));
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "scaled dimensions are strictly positive and bounded by max_edge"
    )]
    let nw = ((f64::from(w) * scale).round() as u32).max(1);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "scaled dimensions are strictly positive and bounded by max_edge"
    )]
    let nh = ((f64::from(h) * scale).round() as u32).max(1);
    image::imageops::resize(&img, nw, nh, FilterType::Triangle)
}

fn rgba_to_bgra_render_image(img: RgbaImage) -> Option<Arc<RenderImage>> {
    let (w, h) = img.dimensions();
    let mut bgra = img.into_raw();
    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let buf = RgbaImage::from_raw(w, h, bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buf)])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downscales_large_wallpaper_proportionally() {
        let big = RgbaImage::new(4000, 2000);
        let scaled = downscale_if_needed(big, 2000);
        assert_eq!(scaled.dimensions(), (2000, 1000));

        let small = RgbaImage::new(800, 600);
        assert_eq!(downscale_if_needed(small, 2000).dimensions(), (800, 600));
    }
}
