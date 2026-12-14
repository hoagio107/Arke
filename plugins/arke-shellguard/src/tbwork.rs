//! Pure monitor geometry and work-area calculation when Arke Shell's bottom taskbar replaces
//! Windows Explorer's taskbar strip.

use serde::{Deserialize, Serialize};

/// Axis-aligned rectangle in virtual desktop device pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    /// Left edge (inclusive).
    pub left: i32,
    /// Top edge (inclusive).
    pub top: i32,
    /// Right edge (exclusive).
    pub right: i32,
    /// Bottom edge (exclusive).
    pub bottom: i32,
}

impl Rect {
    /// Width in pixels (clamped to `>= 0`).
    #[must_use]
    pub const fn width(self) -> i32 {
        let w = self.right.saturating_sub(self.left);
        if w < 0 { 0 } else { w }
    }

    /// Height in pixels (clamped to `>= 0`).
    #[must_use]
    pub const fn height(self) -> i32 {
        let h = self.bottom.saturating_sub(self.top);
        if h < 0 { 0 } else { h }
    }

    /// Whether this rectangle has positive area.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.right > self.left && self.bottom > self.top
    }
}

/// Snapshot of one display monitor's full bounds and work area.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorWorkArea {
    /// Stable device name (e.g. `\\.\DISPLAY1`).
    pub device: String,
    /// Full monitor bounds in virtual desktop pixels.
    pub bounds: Rect,
    /// Work area (monitor minus reserved taskbar/appbar strips).
    pub work: Rect,
    /// Whether this is the primary monitor.
    pub primary: bool,
}

/// Computes the new work area for `monitor` reserving `bar_height_px` along the bottom edge.
///
/// Preserves any top/left/right reservations set by other appbars while ensuring at least half
/// of the monitor's height remains usable (never collapsing the desktop on tiny resolutions).
#[must_use]
pub fn claim_bottom_strip(monitor: &MonitorWorkArea, bar_height_px: i32) -> Rect {
    let clamped = bar_height_px.clamp(0, monitor.bounds.height() / 3);
    let desired_bottom = monitor.bounds.bottom.saturating_sub(clamped);
    Rect {
        left: monitor.work.left.max(monitor.bounds.left),
        top: monitor.work.top.max(monitor.bounds.top),
        right: monitor.work.right.min(monitor.bounds.right),
        bottom: desired_bottom.max(monitor.bounds.top.saturating_add(1)),
    }
}

/// Computes the Desktop Cover rectangle for `monitor`: full monitor width and `height - 1` px so
/// Windows never classifies the borderless desktop surface as an exclusive fullscreen application.
#[must_use]
pub fn desktop_cover_rect(bounds: Rect) -> Rect {
    Rect {
        left: bounds.left,
        top: bounds.top,
        right: bounds.right,
        bottom: bounds
            .bottom
            .saturating_sub(1)
            .max(bounds.top.saturating_add(1)),
    }
}

/// Computes the Windows 11-style bottom taskbar rectangle spanning `monitor.bounds`.
#[must_use]
pub fn bottom_taskbar_rect(bounds: Rect, bar_height_px: i32) -> Rect {
    let h = bar_height_px.clamp(24, (bounds.height() / 3).max(24));
    Rect {
        left: bounds.left,
        top: bounds.bottom.saturating_sub(h).max(bounds.top),
        right: bounds.right,
        bottom: bounds.bottom,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_bottom_strip_and_computes_cover_and_taskbar_rects() {
        let m = MonitorWorkArea {
            device: r"\\.\DISPLAY1".to_owned(),
            bounds: Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            work: Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            },
            primary: true,
        };
        let work = claim_bottom_strip(&m, 44);
        assert_eq!(
            work,
            Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1036,
            }
        );
        let cover = desktop_cover_rect(m.bounds);
        assert_eq!(cover.height(), 1079);
        assert_eq!(cover.width(), 1920);

        let bar = bottom_taskbar_rect(m.bounds, 44);
        assert_eq!(
            bar,
            Rect {
                left: 0,
                top: 1036,
                right: 1920,
                bottom: 1080,
            }
        );
    }
}
