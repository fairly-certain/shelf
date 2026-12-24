//! Small icons. Draws an `NSImage` straight into a 64 px sRGB bitmap and encodes that, instead of
//! `TIFFRepresentation`, which materialises every size the icon has (about 70 MB per app).

#![allow(unsafe_code)]

use std::collections::HashMap;
use std::ptr;
use std::sync::{LazyLock, Mutex, PoisonError};

use rune_objc::app_kit::{
    NSBitmapImageRep, NSGraphicsContext, NSImage, NSRunningApplication, NSWorkspace,
};
use rune_objc::cf::NSString;
use rune_objc::core_graphics::{CGColorSpace, CGContext, CGImage, CGImageAlphaInfo};
use rune_objc::foundation::{NSData, NSDictionary};
use rune_objc::retained::{Retained, autoreleasepool};
use rune_objc::runtime::{AnyObject, NO, NSPoint, NSRect, NSSize, NSUInteger};
use rune_objc::{class, msg_send};

use crate::macos::snapshot::drawn_icon;

/// Edge of every icon Shelf keeps, in pixels. Matches the store's `64×64` icon thumbnails.
const ICON_EDGE_PX: usize = 64;
/// `NSBitmapImageFileTypePNG`.
const NS_BITMAP_IMAGE_FILE_TYPE_PNG: NSUInteger = 4;

/// Bundle ID and bundle path. Two copies of an app at different paths may differ in icon.
type AppKey = (String, String);

/// Icons drawn so far for this process. One entry per app seen in front, a few KB each.
static APP_ICONS: LazyLock<Mutex<HashMap<AppKey, Vec<u8>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// What to draw the icon of.
#[derive(Debug, Clone, Copy)]
pub(super) enum IconOf<'a> {
    /// A running app, by process ID.
    App(i32),
    /// A file, by path.
    File(&'a str),
}

/// PNG icon for the running app `pid`, drawn by the helper on first sight and then kept for the life of the
/// process. Safe to call from any thread.
pub(super) fn app_icon_png(pid: i32, bundle_id: &str) -> Option<Vec<u8>> {
    let path = autoreleasepool(|| {
        let app = NSRunningApplication::with_process_identifier(pid)?;
        Some(app.bundle_url()?.path()?.to_string_utf8())
    })?;
    let key = (bundle_id.to_owned(), path);
    if let Some(known) = lock_icons().get(&key) {
        return Some(known.clone());
    }
    let png = drawn_icon(IconOf::App(pid))?;
    lock_icons().insert(key, png.clone());
    Some(png)
}

fn lock_icons() -> std::sync::MutexGuard<'static, HashMap<AppKey, Vec<u8>>> {
    APP_ICONS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Draws an icon as PNG. Only for the helper's main thread.
pub(super) fn draw(icon: IconOf<'_>) -> Option<Vec<u8>> {
    let raw: *mut NSImage = match icon {
        IconOf::App(pid) => {
            let app = NSRunningApplication::with_process_identifier(pid)?;
            // SAFETY: `-[NSRunningApplication icon]` returns an autoreleased `NSImage *` or null.
            unsafe { msg_send![app.as_objc_ptr(), icon] }
        }
        IconOf::File(path) => {
            let path = NSString::from_str(path);
            let ws = NSWorkspace::shared_workspace();
            // SAFETY: `-[NSWorkspace iconForFile:]` takes an `NSString *` and returns an
            // autoreleased `NSImage *`.
            unsafe { msg_send![ws.as_objc_ptr(), iconForFile: path.as_objc_ptr()] }
        }
    };
    // SAFETY: Retains `raw` if non-null.
    small_png(&*unsafe { Retained::retain_raw(raw) }?)
}

/// Draws `img` into a 64 px bitmap and encodes it as PNG.
fn small_png(img: &NSImage) -> Option<Vec<u8>> {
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
