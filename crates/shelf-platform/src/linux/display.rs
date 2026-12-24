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
