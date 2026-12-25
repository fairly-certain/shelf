//! Active display geometry resolver for bottom-edge Shelf docking on macOS (respects Dock,
//! notch/menu bar, and multi-monitor cursor focus).

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::ptr;

use rune_objc::foundation::NSArray;
use rune_objc::retained::{Retained, autoreleasepool};
use rune_objc::runtime::{CGFloat, NSPoint, NSRect};
use rune_objc::{class, msg_send};

use crate::traits::{DisplayGeometryBackend, ShelfBounds};

#[repr(C)]
#[derive(Clone, Copy)]
struct CgPoint {
    x: f64,
    y: f64,
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreate(source: *const c_void) -> *mut c_void;
    fn CGEventGetLocation(event: *const c_void) -> CgPoint;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

/// Native macOS display geometry adapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacDisplayGeometry;

impl DisplayGeometryBackend for MacDisplayGeometry {
    fn active_shelf_bounds(&self, shelf_height: f32) -> ShelfBounds {
        autoreleasepool(|| resolve_active_screen_bounds(shelf_height)).unwrap_or(ShelfBounds {
            x: 0.0,
            y: 0.0,
            width: 1440.0,
            height: shelf_height,
            scale_factor: 2.0,
        })
    }

    fn active_work_area(&self) -> ShelfBounds {
        autoreleasepool(resolve_active_work_area).unwrap_or(ShelfBounds {
            x: 0.0,
            y: 0.0,
            width: 1440.0,
            height: 900.0,
            scale_factor: 2.0,
        })
    }
}

fn current_cursor_cg_point() -> Option<CgPoint> {
    // SAFETY: `CGEventCreate(NULL)` allocates an event containing the current cursor position.
    let ev = unsafe { CGEventCreate(ptr::null()) };
    if ev.is_null() {
        return None;
    }
    // SAFETY: `ev` is valid and non-null; released immediately after querying location.
    let pt = unsafe {
        let p = CGEventGetLocation(ev);
        CFRelease(ev.cast());
        p
    };
    Some(pt)
}

fn active_screen_info() -> Option<(NSRect, f64, f64)> {
    let screen_cls = class!(NSScreen);
    // SAFETY: `+[NSScreen screens]` returns an autoreleased `NSArray<NSScreen *> *`.
    let raw_screens: *mut NSArray = unsafe { msg_send![screen_cls, screens] };
    // SAFETY: Retains `raw_screens` if non-null.
    let screens = unsafe { Retained::retain_raw(raw_screens) }?;
    let screen_objs = screens.to_vec();
    if screen_objs.is_empty() {
        return None;
    }

    // Primary screen (`screens[0]`) defines the global Cocoa <-> CoreGraphics Y-axis origin.
    // SAFETY: `screens[0]` is a valid `NSScreen`.
    let primary_frame: NSRect = unsafe { msg_send![screen_objs[0].as_ptr(), frame] };
    let primary_height = primary_frame.size.height;

    let cursor_cocoa = current_cursor_cg_point().map(|p| NSPoint {
        x: p.x,
        y: primary_height - p.y,
    });

    let mut chosen = &screen_objs[0];
    if let Some(pt) = cursor_cocoa {
        for scr in &screen_objs {
            // SAFETY: Each element of `+[NSScreen screens]` is an `NSScreen`.
            let frame: NSRect = unsafe { msg_send![scr.as_ptr(), frame] };
            let in_x = pt.x >= frame.origin.x && pt.x < frame.origin.x + frame.size.width;
            let in_y = pt.y >= frame.origin.y && pt.y < frame.origin.y + frame.size.height;
            if in_x && in_y {
                chosen = scr;
                break;
            }
        }
    }

    // SAFETY: `chosen` is a valid retained `NSScreen`.
    let visible: NSRect = unsafe { msg_send![chosen.as_ptr(), visibleFrame] };
    // SAFETY: `chosen` is a valid retained `NSScreen`.
    let scale: CGFloat = unsafe { msg_send![chosen.as_ptr(), backingScaleFactor] };

    Some((visible, primary_height, scale))
}

#[allow(clippy::cast_possible_truncation)]
fn resolve_active_screen_bounds(shelf_height: f32) -> Option<ShelfBounds> {
    let (visible, primary_height, scale) = active_screen_info()?;

    // Convert bottom-anchored Cocoa `visibleFrame` into top-left desktop coordinates matching Rune.
    let bottom_cocoa_y = visible.origin.y;
    let top_cocoa_y = bottom_cocoa_y + f64::from(shelf_height);
    let top_left_y = primary_height - top_cocoa_y;

    Some(ShelfBounds {
        x: visible.origin.x as f32,
        y: top_left_y as f32,
        width: visible.size.width as f32,
        height: shelf_height,
        scale_factor: (scale as f32).max(1.0),
    })
}

#[allow(clippy::cast_possible_truncation)]
fn resolve_active_work_area() -> Option<ShelfBounds> {
    let (visible, primary_height, scale) = active_screen_info()?;

    // Convert bottom-anchored Cocoa `visibleFrame` into top-left desktop coordinates matching Rune.
    let top_left_y = primary_height - (visible.origin.y + visible.size.height);

    Some(ShelfBounds {
        x: visible.origin.x as f32,
        y: top_left_y as f32,
        width: visible.size.width as f32,
        height: visible.size.height as f32,
        scale_factor: (scale as f32).max(1.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_shelf_bounds_returns_positive_width_and_requested_height() {
        let geom = MacDisplayGeometry;
        let bounds = geom.active_shelf_bounds(332.0);
        assert!(bounds.width > 0.0);
        assert_eq!(bounds.height, 332.0);
        assert!(bounds.scale_factor >= 1.0);
        let work = geom.active_work_area();
        assert!(work.width > 0.0);
        assert!(work.height > 0.0);
        assert!(work.scale_factor >= 1.0);
    }
}
