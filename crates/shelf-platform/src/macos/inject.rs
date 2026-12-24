//! Native macOS Accessibility permission check and Quartz (`CGEventPost`) synthetic `⌘V`
//! injection.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::ptr;

use crate::PlatformError;
use crate::traits::{PasteInjectorBackend, PasteOutcome};

/// macOS virtual key code for ANSI `V`.
const KVK_ANSI_V: u16 = 9;
/// `kCGEventFlagMaskCommand` (`1 << 20`).
const CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;
/// `kCGHIDEventTap` (`0`).
const CG_HID_EVENT_TAP: u32 = 0;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    /// CoreFoundation `Boolean` (`unsigned char` / `u8`), non-zero when trusted.
    fn AXIsProcessTrusted() -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
    fn CGEventCreateKeyboardEvent(
        source: *const c_void,
        virtual_key: u16,
        key_down: bool,
    ) -> *mut c_void;
    fn CGEventSetFlags(event: *mut c_void, flags: u64);
    fn CGEventPost(tap: u32, event: *mut c_void);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

/// Native macOS paste shortcut injector using Quartz CoreGraphics events.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacPasteInjector;

impl PasteInjectorBackend for MacPasteInjector {
    fn has_accessibility_permission(&self) -> bool {
        // SAFETY: Pure read-only macOS TCC trust checks (both queried so live System Settings
        // toggles take effect immediately).
        unsafe { AXIsProcessTrusted() != 0 || CGPreflightPostEventAccess() }
    }

    fn send_paste_shortcut(&self) -> Result<PasteOutcome, PlatformError> {
        if !self.has_accessibility_permission() {
            return Ok(PasteOutcome::CopiedOnlyNoAccessibility);
        }

        // SAFETY: `CGEventCreateKeyboardEvent` with null source creates a standard +1 owned
        // keyboard event for `⌘V` key-down and key-up, released immediately after posting.
        unsafe {
            let key_down = CGEventCreateKeyboardEvent(ptr::null(), KVK_ANSI_V, true);
            if key_down.is_null() {
                return Err(PlatformError::Unavailable(
                    "CGEventCreateKeyboardEvent(down) returned null".into(),
                ));
            }
            CGEventSetFlags(key_down, CG_EVENT_FLAG_MASK_COMMAND);
            CGEventPost(CG_HID_EVENT_TAP, key_down);
            CFRelease(key_down.cast());

            let key_up = CGEventCreateKeyboardEvent(ptr::null(), KVK_ANSI_V, false);
            if key_up.is_null() {
                return Err(PlatformError::Unavailable(
                    "CGEventCreateKeyboardEvent(up) returned null".into(),
                ));
            }
            CGEventSetFlags(key_up, CG_EVENT_FLAG_MASK_COMMAND);
            CGEventPost(CG_HID_EVENT_TAP, key_up);
            CFRelease(key_up.cast());
        }

        Ok(PasteOutcome::Pasted)
    }
}
