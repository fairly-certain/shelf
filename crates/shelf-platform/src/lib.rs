//! Portable OS boundary traits for Shelf (clipboard observation, write-back, frontmost app,
//! paste injection, display geometry, and file thumbnails), plus an in-memory fake backend for
//! deterministic tests. Native macOS (Phase 3) and Linux (Phase 5) adapters live here.

use std::fmt::Debug;

/// Logical screen rectangle for docking the bottom shelf on the active display.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShelfBounds {
    /// Horizontal origin in logical points.
    pub x: f32,
    /// Vertical origin in logical points.
    pub y: f32,
    /// Shelf width in logical points.
    pub width: f32,
    /// Shelf height in logical points.
    pub height: f32,
}

/// Deterministic in-memory platform stub used by headless UI and domain tests.
#[derive(Debug, Default)]
pub struct FakePlatform {
    /// Current simulated display bounds.
    pub bounds: Option<ShelfBounds>,
}

impl FakePlatform {
    /// Returns the configured shelf bounds or a standard 1440×332 bottom strip fallback.
    #[must_use]
    pub fn shelf_bounds(&self) -> ShelfBounds {
        self.bounds.unwrap_or(ShelfBounds {
            x: 0.0,
            y: 0.0,
            width: 1440.0,
            height: 332.0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_platform_provides_default_bottom_strip_bounds() {
        let p = FakePlatform::default();
        assert_eq!(p.shelf_bounds().height, 332.0);
    }
}
