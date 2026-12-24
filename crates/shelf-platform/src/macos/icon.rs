//! Small icons. Draws an `NSImage` straight into a 64 px sRGB bitmap and encodes that, instead of
//! `TIFFRepresentation`, which materialises every size the icon has (about 70 MB per app).

#![allow(unsafe_code)]

use std::collections::HashMap;
use std::ptr;
use std::sync::{LazyLock, Mutex, PoisonError};

use rune_objc::app_kit::{NSBitmapImageRep, NSGraphicsContext, NSImage, NSRunningApplication};
use rune_objc::core_graphics::{CGColorSpace, CGContext, CGImage, CGImageAlphaInfo};
use rune_objc::foundation::{NSData, NSDictionary};
use rune_objc::retained::Retained;
use rune_objc::runtime::{AnyObject, NO, NSPoint, NSRect, NSSize, NSUInteger};
use rune_objc::{class, msg_send};

/// Edge of every icon Shelf keeps, in pixels. Matches the store's `64×64` icon thumbnails.
const ICON_EDGE_PX: usize = 64;
/// `NSBitmapImageFileTypePNG`.
const NS_BITMAP_IMAGE_FILE_TYPE_PNG: NSUInteger = 4;

/// Bundle ID and bundle path. Two copies of an app at different paths may differ in icon.
type AppKey = (String, String);

/// Icons rendered so far in this process. One entry per app seen in front, a few KB each.
static APP_ICONS: LazyLock<Mutex<HashMap<AppKey, Option<Vec<u8>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// PNG icon for `app`, rendered on first sight and then kept for the life of the process.
pub(super) fn app_icon_png(app: &NSRunningApplication, bundle_id: &str) -> Option<Vec<u8>> {
    let path = app
        .bundle_url()
        .and_then(|url| url.path())
        .map(|p| p.to_string_utf8())
        .unwrap_or_default();
    let key = (bundle_id.to_owned(), path);
    if let Some(known) = lock_icons().get(&key) {
        return known.clone();
    }
    // SAFETY: `-[NSRunningApplication icon]` returns an autoreleased `NSImage *` or null.
    let raw: *mut NSImage = unsafe { msg_send![app.as_objc_ptr(), icon] };
    // SAFETY: Retains `raw` if non-null.
    let png = unsafe { Retained::retain_raw(raw) }.and_then(|img| small_png(&img));
    lock_icons().insert(key, png.clone());
    png
}

fn lock_icons() -> std::sync::MutexGuard<'static, HashMap<AppKey, Option<Vec<u8>>>> {
    APP_ICONS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Draws `img` into a 64 px bitmap and encodes it as PNG.
pub(super) fn small_png(img: &NSImage) -> Option<Vec<u8>> {
    let space = CGColorSpace::srgb()?;
    // SAFETY: Null data asks Quartz to allocate and own the pixels, so no buffer can dangle.
    let ctx = unsafe {
        CGContext::new_bitmap(
            ptr::null_mut(),
            ICON_EDGE_PX,
            ICON_EDGE_PX,
            8,
            ICON_EDGE_PX * 4,
            Some(&space),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }?;

    let ctx_cls = class!(NSGraphicsContext);
    let cg_ctx: *const CGContext = &raw const *ctx;
    // SAFETY: `ctx` is a live `CGContext`; the wrapper retains it and is autoreleased.
    let raw_ns_ctx: *mut NSGraphicsContext =
        unsafe { msg_send![ctx_cls, graphicsContextWithCGContext: cg_ctx, flipped: NO] };
    // SAFETY: Retains `raw_ns_ctx` if non-null.
    let ns_ctx = unsafe { Retained::retain_raw(raw_ns_ctx) }?;

    // The current context is per thread, and save/restore puts back whatever this thread had.
    NSGraphicsContext::save_graphics_state();
    NSGraphicsContext::set_current_context(Some(&ns_ctx));
    let edge = 64.0;
    img.draw_in_rect(NSRect {
        origin: NSPoint { x: 0.0, y: 0.0 },
        size: NSSize {
            width: edge,
            height: edge,
        },
    });
    NSGraphicsContext::restore_graphics_state();

    encode_png(&*ctx.create_image()?)
}

fn encode_png(image: &CGImage) -> Option<Vec<u8>> {
    let rep_cls = class!(NSBitmapImageRep);
    // SAFETY: `alloc` + `initWithCGImage:` returns an owned (+1) rep retaining `image`, or null.
    let raw_rep: *mut NSBitmapImageRep = unsafe {
        let alloc: *mut AnyObject = msg_send![rep_cls, alloc];
        msg_send![alloc, initWithCGImage: ptr::from_ref(image)]
    };
    // SAFETY: `raw_rep` carries the +1 from the `init` family, or is null.
    let rep = unsafe { Retained::from_retained(raw_rep) }?;

    let dict_cls = class!(NSDictionary);
    // SAFETY: `+[NSDictionary dictionary]` returns an empty autoreleased dictionary.
    let raw_dict: *mut NSDictionary = unsafe { msg_send![dict_cls, dictionary] };
    // SAFETY: Retains `raw_dict` if non-null.
    let no_properties = unsafe { Retained::retain_raw(raw_dict) }?;

    // SAFETY: `rep` and `no_properties` are live, and the call returns autoreleased `NSData *` or
    // null.
    let raw_png: *mut NSData = unsafe {
        msg_send![
            rep.as_objc_ptr(),
            representationUsingType: NS_BITMAP_IMAGE_FILE_TYPE_PNG,
            properties: no_properties.as_ptr()
        ]
    };
    // SAFETY: Retains `raw_png` if non-null.
    let png = unsafe { Retained::retain_raw(raw_png) }?.to_vec();
    (!png.is_empty()).then_some(png)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macos::workspace::running_apps;
    use crate::{ActiveAppBackend, MacWorkspace};
    use rune_objc::retained::autoreleasepool;

    /// A PNG's `IHDR` holds width and height as big-endian `u32` at bytes 16 and 20.
    fn png_size(png: &[u8]) -> (u32, u32) {
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let word = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
        (word(16), word(20))
    }

    #[test]
    fn running_app_icons_are_small_and_cached() {
        autoreleasepool(|| {
            for (app, id) in running_apps() {
                let Some(png) = app_icon_png(&app, &id) else {
                    continue;
                };
                assert_eq!(png_size(&png), (64, 64), "{id}");
                assert!(png.len() < 32 * 1024, "{id}: {} bytes", png.len());
                assert_eq!(app_icon_png(&app, &id), Some(png), "{id}");
            }
        });
    }

    /// Timings over every running app. Run alone, with `/usr/bin/time -l` for peak memory:
    /// `<test binary> report_icon_cost --ignored --nocapture`
    #[test]
    #[ignore = "prints timings, asserts nothing"]
    #[expect(
        clippy::disallowed_methods,
        reason = "home(time): measures real AppKit cost"
    )]
    fn report_icon_cost() {
        let ms = |t: std::time::Instant| t.elapsed().as_secs_f64() * 1e3;
        autoreleasepool(|| {
            for (n, (app, id)) in running_apps().into_iter().enumerate() {
                let t = std::time::Instant::now();
                let bytes = autoreleasepool(|| app_icon_png(&app, &id)).map_or(0, |p| p.len());
                let first = ms(t);
                let t = std::time::Instant::now();
                drop(app_icon_png(&app, &id));
                eprintln!(
                    "app {n}: first {first:.2} ms, cached {:.3} ms, {bytes} bytes",
                    ms(t)
                );
            }
        });
        for _ in 0..5 {
            let t = std::time::Instant::now();
            let found = MacWorkspace.frontmost_pid().is_some();
            eprintln!("frontmost_pid: {:.3} ms ({found})", ms(t));
        }
    }
}
