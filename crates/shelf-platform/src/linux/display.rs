//! Where the shelf docks, from the X11 server's own monitor list.

use crate::linux::x11;
use crate::{DisplayGeometryBackend, ShelfBounds};

/// Where the shelf goes on the main monitor, counted from that monitor's top left corner in the
/// window toolkit's points.
///
/// X11 has pixels and nothing else. On a monitor that GNOME scales, an X11 screen has more of them
/// than GNOME's own, and the desktop's settings say how much larger to draw. `scale` is what the
/// toolkit makes of that: pixels per point.
#[derive(Debug, Clone, Copy)]
pub struct LinuxDisplayGeometry {
    pub scale: f32,
}

impl Default for LinuxDisplayGeometry {
    fn default() -> Self {
        Self { scale: 1.0 }
    }
}

impl LinuxDisplayGeometry {
    fn main_monitor_size(self) -> (f32, f32) {
        x11::with(x11::X11::main_monitor)
            .filter(|m| m.width > 0 && m.height > 0)
            .map_or((1440.0, 900.0), |m| {
                let points = |pixels: u16| f32::from(pixels) / self.scale;
                (points(m.width), points(m.height))
            })
    }
}

impl DisplayGeometryBackend for LinuxDisplayGeometry {
    fn active_shelf_bounds(&self, shelf_height: f32) -> ShelfBounds {
        let (width, height) = self.main_monitor_size();
        ShelfBounds {
            x: 0.0,
            y: (height - shelf_height).max(0.0),
            width,
            height: shelf_height,
            scale_factor: self.scale,
        }
    }

    fn active_work_area(&self) -> ShelfBounds {
        let (width, height) = self.main_monitor_size();
        ShelfBounds {
            x: 0.0,
            y: 0.0,
            width,
            height,
            scale_factor: self.scale,
        }
    }
}

/// Tells the window manager where this process's window belongs on the main monitor. Call it before
/// placing the window or showing it.
///
/// GNOME centres every new window that does not say a person placed it, and takes a hidden window
/// that is shown again for new. It keeps a window that may not be resized at the size in its hints.
/// Rune moves and resizes the window but leaves both out of its hints, so without this the first
/// frames are in the middle of the screen, or as wide as another monitor. GNOME also grows ordinary
/// windows from nothing. A utility window appears whole.
pub fn dock(at: ShelfBounds) {
    #[expect(clippy::cast_possible_truncation, reason = "screen coordinates")]
    let [x, y, width, height] =
        [at.x, at.y, at.width, at.height].map(|points| (points * at.scale_factor).round() as i32);
    x11::with(|server| {
        let monitor = server.main_monitor()?;
        let (left, top) = (i32::from(monitor.x), i32::from(monitor.y));
        server.dock([left + x, top + y, width, height])
    });
}
