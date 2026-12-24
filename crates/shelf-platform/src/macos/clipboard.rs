//! Native macOS `NSPasteboard` reader/writer with O(1) `changeCount` polling, multi-UTI
//! preservation, `SHELF_INTERNAL_UTI` echo suppression, and private unique-pasteboard testing.

#![allow(unsafe_code)]

use std::collections::HashMap;
use std::sync::Mutex;

use rune_objc::app_kit::{NSPasteboard, NSPasteboardItem};
use rune_objc::cf::NSString;
use rune_objc::foundation::{NSData, NSMutableArray};
use rune_objc::retained::{Retained, autoreleasepool};
use rune_objc::runtime::AnyObject;
use rune_objc::{class, msg_send};

use crate::PlatformError;
use crate::macos::workspace::frontmost_app_with_icon_cache;
use crate::traits::{
    ClipboardBackend, ClipboardRepresentation, ClipboardSnapshot, MAX_REPRESENTATION_BYTES,
    SHELF_INTERNAL_UTI,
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
#[derive(Debug)]
pub struct MacClipboard {
    target: PasteboardTarget,
    include_source_app: bool,
    icon_cache: Mutex<HashMap<String, Option<Vec<u8>>>>,
}

impl Default for MacClipboard {
    fn default() -> Self {
        Self::general()
    }
}

impl MacClipboard {
    /// Creates a backend bound to `+[NSPasteboard generalPasteboard]`.
    #[must_use]
    pub fn general() -> Self {
        Self {
            target: PasteboardTarget::General,
            include_source_app: true,
            icon_cache: Mutex::new(HashMap::new()),
        }
    }

    /// Creates a backend bound to a private `+[NSPasteboard pasteboardWithUniqueName]` so tests
    /// exercise real AppKit pasteboard IPC without touching the user's system clipboard.
    pub fn unique() -> Result<Self, PlatformError> {
        let name = autoreleasepool(|| {
            let pb = NSPasteboard::with_unique_name();
            // SAFETY: `-[NSPasteboard name]` returns an `NSString *` identifying the pasteboard.
            let raw_name: *const AnyObject = unsafe { msg_send![pb.as_objc_ptr(), name] };
            // SAFETY: Retains the toll-free bridged `NSString *` if non-null.
            let ns_name = unsafe { NSString::retain_ptr(raw_name) }.ok_or_else(|| {
                PlatformError::Unavailable("unique pasteboard had no name".into())
            })?;
            Ok::<String, PlatformError>(ns_name.to_string_utf8())
        })?;
        Ok(Self {
            target: PasteboardTarget::Unique(name),
            include_source_app: false,
            icon_cache: Mutex::new(HashMap::new()),
        })
    }

    fn resolve_pasteboard(&self) -> Result<Retained<NSPasteboard>, PlatformError> {
        match &self.target {
            PasteboardTarget::General => Ok(NSPasteboard::general_pasteboard()),
            PasteboardTarget::Unique(name) => {
                let ns_name = NSString::from_str(name);
                let cls = class!(NSPasteboard);
                // SAFETY: `+[NSPasteboard pasteboardWithName:]` resolves a live named pasteboard.
                let raw: *mut NSPasteboard =
                    unsafe { msg_send![cls, pasteboardWithName: ns_name.as_objc_ptr()] };
                // SAFETY: Retains the returned `NSPasteboard *` if non-null.
                unsafe { Retained::retain_raw(raw) }.ok_or_else(|| {
                    PlatformError::Unavailable(format!("pasteboardWithName({name}) returned null"))
                })
            }
        }
    }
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
        autoreleasepool(|| {
            let pb = self.resolve_pasteboard()?;
            let change_count = i64::try_from(pb.change_count()).unwrap_or(0);
            let mut items_out = Vec::new();
            let mut is_internal = false;

            if let Some(pb_items) = pb.pasteboard_items() {
                for raw_item in pb_items.to_vec() {
                    // SAFETY: Every element of `-[NSPasteboard pasteboardItems]` is an
                    // `NSPasteboardItem`. Retain it as typed `Retained<NSPasteboardItem>`.
                    let Some(item) = (unsafe {
                        Retained::<NSPasteboardItem>::retain_raw(raw_item.as_ptr().cast())
                    }) else {
                        continue;
                    };

                    let mut reps = Vec::new();
                    for raw_uti in item.types().to_vec() {
                        // SAFETY: Every element of `-[NSPasteboardItem types]` is an `NSString`.
                        let Some(uti_ns) = (unsafe { NSString::retain_ptr(raw_uti.as_ptr()) })
                        else {
                            continue;
                        };
                        let uti = uti_ns.to_string_utf8();
                        if uti == SHELF_INTERNAL_UTI {
                            is_internal = true;
                        }
                        let bytes = match item.data_for_type(&uti_ns) {
                            Some(data) => {
                                if data.len() > MAX_REPRESENTATION_BYTES {
                                    continue;
                                }
                                data.to_vec()
                            }
                            None => Vec::new(),
                        };
                        reps.push(ClipboardRepresentation { uti, bytes });
                    }
                    if !reps.is_empty() {
                        items_out.push(reps);
                    }
                }
            }

            let source_app = if self.include_source_app {
                let mut cache = self
                    .icon_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                frontmost_app_with_icon_cache(&mut cache)
            } else {
                None
            };

            Ok(ClipboardSnapshot {
                change_count,
                items: items_out,
                source_app,
                is_internal,
            })
        })
    }

    fn write_representations(
        &self,
        reps: &[ClipboardRepresentation],
        mark_internal: bool,
    ) -> Result<i64, PlatformError> {
        autoreleasepool(|| {
            let pb = self.resolve_pasteboard()?;
            let _ = pb.clear_contents();

            let item = create_pasteboard_item()?;
            for rep in reps {
                let uti_ns = NSString::from_str(&rep.uti);
                let data_ns = NSData::with_bytes(&rep.bytes);
                if !item.set_data_for_type(&data_ns, &uti_ns) {
                    return Err(PlatformError::Unavailable(format!(
                        "NSPasteboardItem setData:forType: failed for {}",
                        rep.uti
                    )));
                }
            }
            if mark_internal && !reps.iter().any(|r| r.uti == SHELF_INTERNAL_UTI) {
                let marker_uti = NSString::from_str(SHELF_INTERNAL_UTI);
                let empty = NSData::with_bytes(&[]);
                if !item.set_data_for_type(&empty, &marker_uti) {
                    return Err(PlatformError::Unavailable(
                        "NSPasteboardItem failed to set internal echo-suppression marker".into(),
                    ));
                }
            }

            let arr = NSMutableArray::with_capacity(1);
            // SAFETY: `item` is a valid live `NSPasteboardItem` conforming to `NSPasteboardWriting`.
            let item_obj: &AnyObject = unsafe { &*item.as_objc_ptr() };
            arr.add_object(item_obj);

            // SAFETY: Every element of `arr` is an `NSPasteboardItem` (`NSPasteboardWriting`).
            let ok = unsafe { pb.write_objects(&arr) };
            if !ok {
                return Err(PlatformError::Unavailable(
                    "NSPasteboard writeObjects: returned NO".into(),
                ));
            }
            Ok(i64::try_from(pb.change_count()).unwrap_or(0))
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_pasteboard_round_trips_multi_uti_and_internal_marker() {
        let cb = MacClipboard::unique().unwrap();
        let initial = cb.change_count().unwrap();

        let reps = vec![
            ClipboardRepresentation {
                uti: "public.utf8-plain-text".into(),
                bytes: b"hello macos shelf".to_vec(),
            },
            ClipboardRepresentation {
                uti: "public.html".into(),
                bytes: b"<b>hello macos shelf</b>".to_vec(),
            },
        ];
        let next = cb.write_representations(&reps, true).unwrap();
        assert!(next > initial);
        assert_eq!(cb.change_count().unwrap(), next);

        let snap = cb.read_snapshot().unwrap();
        assert_eq!(snap.change_count, next);
        assert!(snap.is_internal);
        assert_eq!(snap.items.len(), 1);
        assert!(snap.all_utis().contains(&"public.utf8-plain-text"));
        assert!(snap.all_utis().contains(&"public.html"));
        assert!(snap.all_utis().contains(&SHELF_INTERNAL_UTI));

        let plain = snap.items[0]
            .iter()
            .find(|r| r.uti == "public.utf8-plain-text")
            .unwrap();
        assert_eq!(plain.bytes, b"hello macos shelf");
    }

    #[test]
    fn unique_pasteboard_without_internal_marker_reports_external_copy() {
        let cb = MacClipboard::unique().unwrap();
        let _ = cb.write_plain_text("external copy", false).unwrap();
        let snap = cb.read_snapshot().unwrap();
        assert!(!snap.is_internal);
        assert!(!snap.all_utis().contains(&SHELF_INTERNAL_UTI));
    }
}
