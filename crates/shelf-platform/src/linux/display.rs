//! Where the shelf docks, from the X11 server's own monitor list.

use crate::linux::x11;
use crate::{DisplayGeometryBackend, ShelfBounds};

/// Native Linux bottom-shelf display geometry resolver.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxDisplayGeometry;

impl DisplayGeometryBackend for LinuxDisplayGeometry {
    fn active_shelf_bounds(&self, shelf_height: f32) -> ShelfBounds {
        let (x, y, width, height) = x11::with(x11::X11::main_monitor)
            .filter(|m| m.width > 0 && m.height > 0)
            .map_or((0.0, 0.0, 1440.0, 900.0), |m| {
                (
                    f32::from(m.x),
                    f32::from(m.y),
                    f32::from(m.width),
                    f32::from(m.height),
                )
            });
        ShelfBounds {
            x,
            y: (y + height - shelf_height).max(y),
            width: width.max(900.0),
            height: shelf_height,
            scale_factor: 1.0,
        }
    }
}

/// Tells the window manager where this process's window belongs. Call it before placing the window
/// or showing it.
///
/// GNOME centres every new window that does not say a person placed it, and takes a hidden window
/// that is shown again for new. It keeps a window that may not be resized at the size in its hints.
/// Rune moves and resizes the window but leaves both out of its hints, so without this the first
/// frames are in the middle of the screen, or as wide as another monitor. GNOME also grows ordinary
/// windows from nothing. A utility window appears whole.
pub fn dock(at: ShelfBounds) {
    #[expect(clippy::cast_possible_truncation, reason = "screen coordinates")]
    let place = [at.x, at.y, at.width, at.height].map(|points| points.round() as i32);
    x11::with(|server| server.dock(place));
}
