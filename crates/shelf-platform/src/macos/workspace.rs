//! Native macOS `NSWorkspace` & `NSRunningApplication` integration for frontmost app metadata,
//! focus restoration, and file icon/metadata inspection.

#![allow(unsafe_code)]

use std::path::Path;

use rune_objc::app_kit::{NSRunningApplication, NSWorkspace};
use rune_objc::cf::NSString;
use rune_objc::msg_send;
use rune_objc::retained::{Retained, autoreleasepool};
use rune_objc::runtime::{AnyObject, BOOL, NSUInteger, from_objc_bool};

use crate::PlatformError;
use crate::macos::context;
use crate::macos::icon::{IconOf, app_icon_png};
use crate::macos::snapshot::drawn_icon;
use crate::traits::{
    ActiveAppBackend, ActiveAppInfo, CaretBounds, FilePreviewBackend, FileQuickInfo, WindowContext,
};

/// Cooperative activation (`0`, non-deprecated on macOS 14+): brings forward the target app's
/// active window without using the deprecated `NSApplicationActivateIgnoringOtherApps` flag.
const NS_APPLICATION_ACTIVATE_DEFAULT: NSUInteger = 0;

/// Native macOS workspace and file inspection adapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacWorkspace;

impl MacWorkspace {
    /// Fast, icon-free `(bundle_id, name)` lookup for a running `pid` (never spawns an icon helper).
    pub fn app_identity_for_pid(pid: i32) -> Option<(Option<String>, String)> {
        let info = app_info_for_pid(pid)?;
        let bundle = (!info.bundle_id.is_empty()).then_some(info.bundle_id);
        Some((bundle, info.name))
    }
}

impl ActiveAppBackend for MacWorkspace {
    /// Starts a helper process to draw the icon of an app not seen before, which takes about
    /// 70 ms. Use [`Self::frontmost_pid`] where someone is waiting.
    fn frontmost_app(&self) -> Option<ActiveAppInfo> {
        let mut app = autoreleasepool(|| app_info(&*frontmost_running_app()?))?;
        app.icon_png = app_icon_png(app.pid, &app.bundle_id);
        Some(app)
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

    fn frontmost_context(&self, pid: i32) -> WindowContext {
        context::frontmost_context(pid)
    }

    fn focused_caret_bounds(&self, pid: i32) -> Option<CaretBounds> {
        context::focused_caret_bounds(pid)
    }
}

impl FilePreviewBackend for MacWorkspace {
    fn inspect_file(&self, path: &Path) -> FileQuickInfo {
        let mut info = FileQuickInfo::from_metadata(path);
        if info.exists {
            info.thumb_png = drawn_icon(IconOf::File(&info.path));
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

/// Name and bundle ID, without an icon, of the running app `pid`. `NSRunningApplication` is documented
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
    Some(ActiveAppInfo {
        bundle_id,
        name,
        pid: app.process_identifier(),
        icon_png: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests do not check for the helper argument in their `main`, so no helper can be started.
    /// `tests/mac_pasteboard.rs` covers the icons themselves.
    #[test]
    fn icons_are_never_drawn_in_this_process() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let info = MacWorkspace.inspect_file(&path);
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let expected = modified
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        assert_eq!(info.modified_at_ms.map(u128::from), Some(expected));
        assert_eq!(info.thumb_png, None);

        let app = MacWorkspace.frontmost_app().expect("no app is in front");
        assert_eq!(app.icon_png, None);

        let gone = MacWorkspace.inspect_file(Path::new("/nonexistent/shelf"));
        assert!(!gone.exists && gone.modified_at_ms.is_none());
    }
}
