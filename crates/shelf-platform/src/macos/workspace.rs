//! Native macOS `NSWorkspace` & `NSRunningApplication` integration for frontmost app metadata,
//! focus restoration, and file icon/metadata inspection.

#![allow(unsafe_code)]

use std::collections::HashMap;
use std::path::Path;

use rune_objc::app_kit::{NSBitmapImageRep, NSImage, NSRunningApplication, NSWorkspace};
use rune_objc::cf::NSString;
use rune_objc::foundation::{NSData, NSDictionary};
use rune_objc::retained::{Retained, autoreleasepool};
use rune_objc::runtime::{AnyObject, BOOL, NSUInteger, from_objc_bool};
use rune_objc::{class, msg_send};

use crate::PlatformError;
use crate::traits::{ActiveAppBackend, ActiveAppInfo, FilePreviewBackend, FileQuickInfo};

/// `NSBitmapImageFileTypePNG` (`4` in AppKit).
const NS_BITMAP_IMAGE_FILE_TYPE_PNG: NSUInteger = 4;
/// Cooperative activation (`0`, non-deprecated on macOS 14+): brings forward the target app's
/// active window without using the deprecated `NSApplicationActivateIgnoringOtherApps` flag.
const NS_APPLICATION_ACTIVATE_DEFAULT: NSUInteger = 0;

/// Native macOS workspace and file inspection adapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacWorkspace;

impl ActiveAppBackend for MacWorkspace {
    fn frontmost_app(&self) -> Option<ActiveAppInfo> {
        autoreleasepool(|| {
            let mut empty_cache = HashMap::new();
            frontmost_app_with_icon_cache(&mut empty_cache)
        })
    }

    fn activate_pid(&self, pid: i32) -> Result<(), PlatformError> {
        autoreleasepool(|| {
            let Some(app) = NSRunningApplication::with_process_identifier(pid) else {
                return Err(PlatformError::Unavailable(format!(
                    "no running application for pid {pid}"
                )));
            };
            // SAFETY: `activateWithOptions:` is a standard AppKit method on `NSRunningApplication`.
            let ok: BOOL = unsafe {
                msg_send![
                    app.as_objc_ptr(),
                    activateWithOptions: NS_APPLICATION_ACTIVATE_DEFAULT
                ]
            };
            if from_objc_bool(ok) {
                Ok(())
            } else {
                Err(PlatformError::Unavailable(format!(
                    "failed to activate pid {pid}"
                )))
            }
        })
    }
}

impl FilePreviewBackend for MacWorkspace {
    fn inspect_file(&self, path: &Path) -> FileQuickInfo {
        let meta = std::fs::metadata(path).ok();
        let exists = meta.is_some();
        let is_dir = meta.as_ref().is_some_and(std::fs::Metadata::is_dir);
        let byte_size = meta.as_ref().map(std::fs::Metadata::len);
        let path_str = path.to_string_lossy().into_owned();

        let thumb_png = if exists {
            autoreleasepool(|| {
                let ws = NSWorkspace::shared_workspace();
                let ns_path = NSString::from_str(&path_str);
                // SAFETY: `-[NSWorkspace iconForFile:]` returns an autoreleased `NSImage *`.
                let raw_img: *mut NSImage =
                    unsafe { msg_send![ws.as_objc_ptr(), iconForFile: ns_path.as_objc_ptr()] };
                // SAFETY: Retains `raw_img` if non-null.
                let img = unsafe { Retained::retain_raw(raw_img) }?;
                ns_image_to_png(&img)
            })
        } else {
            None
        };

        FileQuickInfo {
            path: path_str,
            exists,
            is_dir,
            byte_size,
            thumb_png,
        }
    }
}

/// Reads frontmost application metadata, caching encoded PNG icons by `bundle_id` so repeated
/// copies from the same app avoid re-encoding AppKit icons.
pub(crate) fn frontmost_app_with_icon_cache(
    icon_cache: &mut HashMap<String, Option<Vec<u8>>>,
) -> Option<ActiveAppInfo> {
    let ws = NSWorkspace::shared_workspace();
    // SAFETY: `-[NSWorkspace frontmostApplication]` returns the active `NSRunningApplication *`.
    let raw_app: *mut NSRunningApplication =
        unsafe { msg_send![ws.as_objc_ptr(), frontmostApplication] };
    // SAFETY: Retains `raw_app` if non-null.
    let app = unsafe { Retained::retain_raw(raw_app) }?;

    let bundle_id = app
        .bundle_identifier()
        .map(|s| s.to_string_utf8())
        .unwrap_or_default();
    if bundle_id.is_empty() {
        return None;
    }

    // SAFETY: `-[NSRunningApplication localizedName]` returns an autoreleased `NSString *`.
    let raw_name: *const AnyObject = unsafe { msg_send![app.as_objc_ptr(), localizedName] };
    // SAFETY: Retains the toll-free bridged `NSString *` if non-null.
    let name = unsafe { NSString::retain_ptr(raw_name) }
        .map(|s| s.to_string_utf8())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| bundle_id.clone());

    let pid = app.process_identifier();
    let icon_png = if let Some(cached) = icon_cache.get(&bundle_id) {
        cached.clone()
    } else {
        // SAFETY: `-[NSRunningApplication icon]` returns an autoreleased `NSImage *`.
        let raw_icon: *mut NSImage = unsafe { msg_send![app.as_objc_ptr(), icon] };
        // SAFETY: Retains `raw_icon` if non-null.
        let encoded =
            unsafe { Retained::retain_raw(raw_icon) }.and_then(|img| ns_image_to_png(&img));
        icon_cache.insert(bundle_id.clone(), encoded.clone());
        encoded
    };

    Some(ActiveAppInfo {
        bundle_id,
        name,
        pid,
        icon_png,
    })
}

fn ns_image_to_png(img: &NSImage) -> Option<Vec<u8>> {
    // SAFETY: `-[NSImage TIFFRepresentation]` returns an autoreleased `NSData *`.
    let raw_tiff: *mut NSData = unsafe { msg_send![img.as_objc_ptr(), TIFFRepresentation] };
    // SAFETY: Retains `raw_tiff` if non-null.
    let tiff = unsafe { Retained::retain_raw(raw_tiff) }?;
    let rep = NSBitmapImageRep::with_data(&tiff)?;

    let empty_dict_cls = class!(NSDictionary);
    // SAFETY: `+[NSDictionary dictionary]` returns an empty autoreleased `NSDictionary *`.
    let raw_dict: *mut NSDictionary = unsafe { msg_send![empty_dict_cls, dictionary] };
    // SAFETY: Retains `raw_dict` if non-null.
    let empty_dict = unsafe { Retained::retain_raw(raw_dict) }?;

    // SAFETY: `representationUsingType:properties:` encodes the bitmap rep as PNG `NSData *`.
    let raw_png: *mut NSData = unsafe {
        msg_send![
            rep.as_objc_ptr(),
            representationUsingType: NS_BITMAP_IMAGE_FILE_TYPE_PNG,
            properties: empty_dict.as_ptr()
        ]
    };
    // SAFETY: Retains `raw_png` if non-null.
    let png_data = unsafe { Retained::retain_raw(raw_png) }?;
    let bytes = png_data.to_vec();
    if bytes.is_empty() { None } else { Some(bytes) }
}
