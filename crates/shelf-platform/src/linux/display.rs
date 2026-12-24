//! Native Linux active-display geometry resolver (`xrandr --current` with clean fallback for
//! headless and Wayland environments).

use std::time::Duration;

use crate::linux::process::{command_exists, run_bounded_stdout};
use crate::{DisplayGeometryBackend, ShelfBounds};

const DISPLAY_CMD_TIMEOUT: Duration = Duration::from_millis(300);

/// Native Linux bottom-shelf display geometry resolver.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxDisplayGeometry;

impl DisplayGeometryBackend for LinuxDisplayGeometry {
    fn active_shelf_bounds(&self, shelf_height: f32) -> ShelfBounds {
        if let Some(bounds) = query_xrandr_bounds(shelf_height) {
            return bounds;
        }
        ShelfBounds {
            x: 0.0,
            y: (900.0 - shelf_height).max(0.0),
            width: 1440.0,
            height: shelf_height,
            scale_factor: 1.0,
        }
    }
}

fn query_xrandr_bounds(shelf_height: f32) -> Option<ShelfBounds> {
    if std::env::var_os("DISPLAY").is_none() || !command_exists("xrandr") {
        return None;
    }
    let out = run_bounded_stdout("xrandr", &["--current"], 64 * 1024, DISPLAY_CMD_TIMEOUT).ok()?;
    let stdout = String::from_utf8_lossy(&out);
    parse_xrandr_primary_bounds(&stdout, shelf_height)
}

/// Parses `xrandr --current` output for the primary connected monitor geometry (`WxH+X+Y`),
/// falling back to the first connected monitor with an active geometry token.
pub(crate) fn parse_xrandr_primary_bounds(output: &str, shelf_height: f32) -> Option<ShelfBounds> {
    let mut first_connected: Option<(f32, f32, f32, f32)> = None;
    for line in output.lines() {
        if !line.contains(" connected") {
            continue;
        }
        let is_primary = line.contains(" primary ");
        if let Some(geom) = line.split_whitespace().find_map(parse_geometry_token) {
            if is_primary {
                return Some(bounds_from_rect(geom, shelf_height));
            }
            if first_connected.is_none() {
                first_connected = Some(geom);
            }
        }
    }
    first_connected.map(|geom| bounds_from_rect(geom, shelf_height))
}

fn bounds_from_rect((w, h, x, y): (f32, f32, f32, f32), shelf_height: f32) -> ShelfBounds {
    ShelfBounds {
        x,
        y: (y + h - shelf_height).max(y),
        width: w.max(900.0),
        height: shelf_height,
        scale_factor: 1.0,
    }
}

fn parse_geometry_token(tok: &str) -> Option<(f32, f32, f32, f32)> {
    let (dims, rest) = tok.split_once('+')?;
    let (w_str, h_str) = dims.split_once('x')?;
    let (x_str, y_str) = rest.split_once('+')?;
    let w = w_str.parse::<f32>().ok()?;
    let h = h_str.parse::<f32>().ok()?;
    let x = x_str.parse::<f32>().ok()?;
    let y = y_str.parse::<f32>().ok()?;
    if w > 0.0 && h > 0.0 {
        Some((w, h, x, y))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xrandr_primary_and_secondary_monitors() {
        let sample = "\
Screen 0: minimum 320 x 200, current 3840 x 1440, maximum 16384 x 16384
DP-1 connected 1920x1080+0+0 (normal left inverted right) 527mm x 296mm
DP-2 connected primary 2560x1440+1920+0 (normal left inverted right) 597mm x 336mm
";
        let bounds = parse_xrandr_primary_bounds(sample, 336.0).unwrap();
        assert_eq!(bounds.x, 1920.0);
        assert_eq!(bounds.y, 1440.0 - 336.0);
        assert_eq!(bounds.width, 2560.0);
        assert_eq!(bounds.height, 336.0);
    }
}
