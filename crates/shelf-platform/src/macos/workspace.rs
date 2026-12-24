//! Native macOS `NSWorkspace` & `NSRunningApplication` integration for frontmost app metadata,
//! focus restoration, and file icon/metadata inspection.

#![allow(unsafe_code)]

use std::path::Path;

use rune_objc::app_kit::{NSImage, NSRunningApplication, NSWorkspace};
use rune_objc::cf::NSString;
use rune_objc::msg_send;
use rune_objc::retained::{Retained, autoreleasepool};
use rune_objc::runtime::{AnyObject, BOOL, NSUInteger, from_objc_bool};

use crate::PlatformError;
use crate::macos::icon::{app_icon_png, small_png};
use crate::traits::{ActiveAppBackend, ActiveAppInfo, FilePreviewBackend, FileQuickInfo};

/// Cooperative activation (`0`, non-deprecated on macOS 14+): brings forward the target app's
/// active window without using the deprecated `NSApplicationActivateIgnoringOtherApps` flag.
const NS_APPLICATION_ACTIVATE_DEFAULT: NSUInteger = 0;

/// Native macOS workspace and file inspection adapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacWorkspace;

impl ActiveAppBackend for MacWorkspace {
    fn frontmost_app(&self) -> Option<ActiveAppInfo> {
        autoreleasepool(|| app_info(&*frontmost_running_app()?))
    }

    fn frontmost_pid(&self) -> Option<i32> {
        autoreleasepool(|| frontmost_running_app().map(|app| app.process_identifier()))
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
        let mut info = FileQuickInfo::from_metadata(path);
        if info.exists {
            info.thumb_png = autoreleasepool(|| {
                let ws = NSWorkspace::shared_workspace();
                let ns_path = NSString::from_str(&info.path);
                // SAFETY: `-[NSWorkspace iconForFile:]` returns an autoreleased `NSImage *`.
                let raw_img: *mut NSImage =
                    unsafe { msg_send![ws.as_objc_ptr(), iconForFile: ns_path.as_objc_ptr()] };
                // SAFETY: Retains `raw_img` if non-null.
                small_png(&*unsafe { Retained::retain_raw(raw_img) }?)
            });
        }
        info
    }
}

/// The frontmost application, or `None` when nothing is in front.
pub(super) fn frontmost_running_app() -> Option<Retained<NSRunningApplication>> {
    let ws = NSWorkspace::shared_workspace();
    // SAFETY: `-[NSWorkspace frontmostApplication]` returns an autoreleased
    // `NSRunningApplication *` or null.
    let raw: *mut NSRunningApplication =
        unsafe { msg_send![ws.as_objc_ptr(), frontmostApplication] };
    // SAFETY: Retains `raw` if non-null.
    unsafe { Retained::retain_raw(raw) }
}

/// Name, bundle ID and cached icon for the running app `pid`. `NSRunningApplication` is documented
/// as thread safe, and an app's name and bundle do not change while it runs.
pub(super) fn app_info_for_pid(pid: i32) -> Option<ActiveAppInfo> {
    autoreleasepool(|| app_info(&*NSRunningApplication::with_process_identifier(pid)?))
}

fn app_info(app: &NSRunningApplication) -> Option<ActiveAppInfo> {
    let bundle_id = app
        .bundle_identifier()
        .map(|s| s.to_string_utf8())
        .filter(|s| !s.is_empty())?;
    // SAFETY: `-[NSRunningApplication localizedName]` returns an autoreleased `NSString *` or null.
    let raw_name: *const AnyObject = unsafe { msg_send![app.as_objc_ptr(), localizedName] };
    // SAFETY: Retains the toll-free bridged `NSString *` if non-null.
    let name = unsafe { NSString::retain_ptr(raw_name) }
        .map(|s| s.to_string_utf8())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| bundle_id.clone());
    let icon_png = app_icon_png(app, &bundle_id);
    Some(ActiveAppInfo {
        bundle_id,
        name,
        pid: app.process_identifier(),
        icon_png,
    })
}

/// Every running app that shows in the Dock, with its bundle ID.
#[cfg(test)]
pub(super) fn running_apps() -> Vec<(Retained<NSRunningApplication>, String)> {
    use rune_objc::app_kit::NSApplicationActivationPolicy;
    use rune_objc::foundation::NSArray;

    let ws = NSWorkspace::shared_workspace();
    // SAFETY: `-[NSWorkspace runningApplications]` returns an autoreleased `NSArray *`.
    let raw: *mut NSArray = unsafe { msg_send![ws.as_objc_ptr(), runningApplications] };
    // SAFETY: Retains `raw` if non-null.
    let apps = unsafe { Retained::retain_raw(raw) }.unwrap();
    apps.to_vec()
        .into_iter()
        // SAFETY: Every element of `runningApplications` is an `NSRunningApplication`.
        .map(|app| unsafe { app.cast::<NSRunningApplication>() })
        .filter(|app| app.activation_policy() == NSApplicationActivationPolicy::Regular)
        .filter_map(|app| {
            let id = app.bundle_identifier()?.to_string_utf8();
            Some((app, id))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_file_reports_modified_time_and_a_small_icon() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let info = MacWorkspace.inspect_file(&path);
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let expected = modified
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        assert_eq!(info.modified_at_ms.map(u128::from), Some(expected));
        assert!(info.thumb_png.is_some_and(|png| png.len() < 32 * 1024));

        let gone = MacWorkspace.inspect_file(Path::new("/nonexistent/shelf"));
        assert!(!gone.exists && gone.modified_at_ms.is_none() && gone.thumb_png.is_none());
    }

    #[test]
    fn frontmost_pid_agrees_with_frontmost_app() {
        let pid = MacWorkspace.frontmost_pid();
        // `frontmost_app` also needs a bundle ID, which a bare executable in front would not have.
        if let Some(app) = MacWorkspace.frontmost_app() {
            assert_eq!(pid, Some(app.pid));
        }
    }
}
