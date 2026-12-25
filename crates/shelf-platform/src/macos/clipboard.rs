//! Native macOS `NSPasteboard` access: O(1) `changeCount` polling, one `NSPasteboardItem` per copied
//! item on write, and reads through a short-lived helper process (see [`super::helper`]).

#![allow(unsafe_code)]

use rune_objc::app_kit::{NSPasteboard, NSPasteboardItem};
use rune_objc::cf::NSString;
use rune_objc::foundation::{NSData, NSMutableArray};
use rune_objc::retained::{Retained, autoreleasepool};
use rune_objc::runtime::AnyObject;
use rune_objc::{class, msg_send};
use std::time::Duration;

use crate::PlatformError;
use crate::macos::icon::app_icon_png;
use crate::macos::snapshot::{self, Budget};
use crate::traits::{
    ClipboardBackend, ClipboardRepresentation, ClipboardSnapshot, SHELF_INTERNAL_UTI,
    SOURCE_URL_UTI, split_repeated_types,
};

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}
#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

#[derive(Debug)]
enum PasteboardTarget {
    General,
    Unique(String),
}

/// Native macOS AppKit `NSPasteboard` backend.
///
/// Write from the main thread. Read from a background thread: a read can take seconds when the app
/// that copied is slow. The program's `main` must start with
/// [`crate::run_helper_if_requested`] for reads to work.
#[derive(Debug)]
pub struct MacClipboard {
    target: PasteboardTarget,
    budget: Budget,
}

impl Default for MacClipboard {
    fn default() -> Self {
        Self::general()
    }
}

impl MacClipboard {
    /// Creates a backend bound to `+[NSPasteboard generalPasteboard]`.
    #[must_use]
    pub const fn general() -> Self {
        Self {
            target: PasteboardTarget::General,
            budget: Budget::DEFAULT,
        }
    }

    /// Creates a backend bound to a private `+[NSPasteboard pasteboardWithUniqueName]` so tests
    /// exercise real AppKit pasteboard IPC without touching the user's system clipboard. Snapshots
    /// from it carry no source app.
    pub fn unique() -> Result<Self, PlatformError> {
        let name = autoreleasepool(|| pasteboard_name(&NSPasteboard::with_unique_name()))?;
        Ok(Self {
            target: PasteboardTarget::Unique(name),
            budget: Budget::DEFAULT,
        })
    }

    /// Shortens how long a read waits for a stuck source app.
    #[must_use]
    pub const fn with_read_budget(mut self, per_type: Duration, total: Duration) -> Self {
        self.budget = Budget { per_type, total };
        self
    }

    /// Name other processes can open this pasteboard by.
    pub fn name(&self) -> Result<String, PlatformError> {
        match &self.target {
            PasteboardTarget::General => {
                autoreleasepool(|| pasteboard_name(&NSPasteboard::general_pasteboard()))
            }
            PasteboardTarget::Unique(name) => Ok(name.clone()),
        }
    }

    fn resolve_pasteboard(&self) -> Result<Retained<NSPasteboard>, PlatformError> {
        match &self.target {
            PasteboardTarget::General => Ok(NSPasteboard::general_pasteboard()),
            PasteboardTarget::Unique(name) => pasteboard_named(name).ok_or_else(|| {
                PlatformError::Unavailable(format!("pasteboardWithName({name}) returned null"))
            }),
        }
    }

    fn write(
        &self,
        items: &[&[ClipboardRepresentation]],
        mark_internal: bool,
    ) -> Result<i64, PlatformError> {
        autoreleasepool(|| {
            // Build everything first, so a failure leaves the old contents alone and other
            // clipboard tools see an empty board for as short a time as possible.
            let mut split = split_repeated_types(items);
            // Clips from before Shelf kept the address beside a clip still have it as a format.
            for reps in &mut split {
                reps.retain(|rep| rep.uti != SOURCE_URL_UTI);
            }
            split.retain(|reps| !reps.is_empty());
            let arr = NSMutableArray::with_capacity(split.len());
            let marker = ClipboardRepresentation {
                uti: SHELF_INTERNAL_UTI.to_owned(),
                bytes: Vec::new(),
            };
            let needs_marker =
                mark_internal && !split.iter().flatten().any(|r| r.uti == SHELF_INTERNAL_UTI);
            for (at, reps) in split.iter().enumerate() {
                let item = create_pasteboard_item()?;
                // One marker, last in the first item, where it cannot change which type an app
                // prefers. Readers look for it across every item.
                let extra = (needs_marker && at == 0).then_some(&marker);
                for rep in reps.iter().copied().chain(extra) {
                    let uti = NSString::from_str(&rep.uti);
                    if !item.set_data_for_type(&NSData::with_bytes(&rep.bytes), &uti) {
                        return Err(PlatformError::InvalidData(format!(
                            "macOS rejected the clipboard type {}",
                            rep.uti
                        )));
                    }
                }
                // SAFETY: `item` is a live `NSPasteboardItem`, and `arr` retains it.
                arr.add_object(unsafe { &*item.as_objc_ptr() });
            }
            if arr.is_empty() {
                return Err(PlatformError::InvalidData(
                    "nothing to write to the clipboard".into(),
                ));
            }

            let pb = self.resolve_pasteboard()?;
            let _ = pb.clear_contents();
            // SAFETY: Every element of `arr` is an `NSPasteboardItem` (`NSPasteboardWriting`).
            if !unsafe { pb.write_objects(&arr) } {
                return Err(PlatformError::Unavailable(
                    "NSPasteboard writeObjects: returned NO".into(),
                ));
            }
            Ok(i64::try_from(pb.change_count()).unwrap_or(0))
        })
    }
}

/// Opens the pasteboard called `name`, creating it if there is none.
pub(super) fn pasteboard_named(name: &str) -> Option<Retained<NSPasteboard>> {
    let ns_name = NSString::from_str(name);
    let cls = class!(NSPasteboard);
    // SAFETY: `+[NSPasteboard pasteboardWithName:]` takes an `NSString *` and returns an
    // autoreleased pasteboard or null.
    let raw: *mut NSPasteboard =
        unsafe { msg_send![cls, pasteboardWithName: ns_name.as_objc_ptr()] };
    // SAFETY: Retains `raw` if non-null.
    unsafe { Retained::retain_raw(raw) }
}

fn pasteboard_name(pb: &NSPasteboard) -> Result<String, PlatformError> {
    // SAFETY: `-[NSPasteboard name]` returns an autoreleased `NSString *`.
    let raw: *const AnyObject = unsafe { msg_send![pb.as_objc_ptr(), name] };
    // SAFETY: Retains the toll-free bridged `NSString *` if non-null.
    unsafe { NSString::retain_ptr(raw) }
        .map(|name| name.to_string_utf8())
        .ok_or_else(|| PlatformError::Unavailable("pasteboard has no name".into()))
}

impl Drop for MacClipboard {
    fn drop(&mut self) {
        if let PasteboardTarget::Unique(_) = &self.target {
            autoreleasepool(|| {
                if let Ok(pb) = self.resolve_pasteboard() {
                    // SAFETY: Releases the private pasteboard server allocation created via
                    // `pasteboardWithUniqueName` (never called on `generalPasteboard`).
                    unsafe {
                        let (): () = msg_send![pb.as_objc_ptr(), releaseGlobally];
                    }
                }
            });
        }
    }
}

impl ClipboardBackend for MacClipboard {
    fn change_count(&self) -> Result<i64, PlatformError> {
        autoreleasepool(|| {
            let pb = self.resolve_pasteboard()?;
            Ok(i64::try_from(pb.change_count()).unwrap_or(0))
        })
    }

    fn read_snapshot(&self) -> Result<ClipboardSnapshot, PlatformError> {
        let mut snapshot =
            snapshot::read(&self.name()?, self.budget, &|| self.change_count().ok())?;
        snapshot
            .source_app
            .take_if(|_| matches!(self.target, PasteboardTarget::Unique(_)));
        if let Some(app) = &mut snapshot.source_app {
            app.icon_png = app_icon_png(app.pid, &app.bundle_id);
        }
        Ok(snapshot)
    }

    fn write_representations(
        &self,
        reps: &[ClipboardRepresentation],
        mark_internal: bool,
    ) -> Result<i64, PlatformError> {
        self.write(&[reps], mark_internal)
    }

    fn write_items(
        &self,
        items: &[Vec<ClipboardRepresentation>],
        mark_internal: bool,
    ) -> Result<i64, PlatformError> {
        let items: Vec<&[ClipboardRepresentation]> = items.iter().map(Vec::as_slice).collect();
        self.write(&items, mark_internal)
    }
}

fn create_pasteboard_item() -> Result<Retained<NSPasteboardItem>, PlatformError> {
    let cls = class!(NSPasteboardItem);
    // SAFETY: `+[NSPasteboardItem new]` allocates and initializes a new owning (+1) instance.
    let raw: *mut NSPasteboardItem = unsafe { msg_send![cls, new] };
    // SAFETY: `new` returns an owned (+1) pointer; `from_retained` takes ownership without extra retain.
    unsafe { Retained::from_retained(raw) }
        .ok_or_else(|| PlatformError::Unavailable("NSPasteboardItem new returned null".into()))
}
