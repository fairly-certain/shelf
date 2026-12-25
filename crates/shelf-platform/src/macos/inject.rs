//! Accessibility permission check and synthetic `⌘V` through Quartz events.

#![allow(unsafe_code)]

use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::NonNull;

use crate::PlatformError;
use crate::macos::context::cf_value_to_string;
use crate::traits::{PasteInjectorBackend, PasteOutcome};

/// Virtual key code of `V` on ANSI, ISO and JIS QWERTY keyboards.
const KVK_ANSI_V: u16 = 9;
/// Highest virtual key code a keyboard layout maps.
const MAX_KEY_CODE: u16 = 127;
/// `kCGEventFlagMaskCommand` with the device bit for the left Command key, which some apps check.
const COMMAND_FLAGS: u64 = 0x0010_0000 | 0x8;
/// `kCGEventSourceStatePrivate`: a modifier state of our own, independent of keys physically held.
const CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
/// `kCGSessionEventTap`: after the point where the hardware's modifier state is merged in.
const CG_SESSION_EVENT_TAP: u32 = 1;
/// `cmdKey >> 8`, the modifier state `UCKeyTranslate` expects for Command held.
const UC_COMMAND_STATE: u32 = 1;
/// `kUCKeyActionDown`.
const UC_KEY_ACTION_DOWN: u16 = 0;
/// `kUCKeyTranslateNoDeadKeysMask`.
const UC_NO_DEAD_KEYS: u32 = 1;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    /// CoreFoundation `Boolean` (`unsigned char` / `u8`), non-zero when trusted.
    fn AXIsProcessTrusted() -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
    fn CGEventSourceCreate(state: i32) -> *mut c_void;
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
    fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    static kTISPropertyInputSourceID: *const c_void;
    static kTISPropertyUnicodeKeyLayoutData: *const c_void;
    fn TISCopyCurrentKeyboardLayoutInputSource() -> *mut c_void;
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *mut c_void;
    fn TISGetInputSourceProperty(source: *const c_void, key: *const c_void) -> *const c_void;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const c_void,
        key_code: u16,
        action: u16,
        modifiers: u32,
        keyboard_type: u32,
        options: u32,
        dead_key_state: *mut u32,
        max_len: usize,
        len: *mut usize,
        out: *mut u16,
    ) -> i32;
    /// Carbon `Boolean`, non-zero while any app has secure keyboard input on.
    fn IsSecureEventInputEnabled() -> u8;
}

unsafe extern "C" {
    fn pthread_main_np() -> i32;
}

/// Returns `true` when macOS Accessibility permission is granted to this process.
pub(super) fn is_ax_trusted() -> bool {
    // SAFETY: Pure read-only macOS TCC trust check; intentionally uncached so live System
    // Settings toggles take effect immediately.
    unsafe { AXIsProcessTrusted() != 0 }
}

/// An owned CoreFoundation object, released on drop.
pub(super) struct Owned(NonNull<c_void>);

impl Owned {
    /// # Safety
    ///
    /// `raw` must be null or a CoreFoundation object whose +1 retain passes to the result.
    pub(super) unsafe fn new(raw: *mut c_void) -> Option<Self> {
        NonNull::new(raw).map(Self)
    }

    pub(super) const fn as_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: `Owned::new` took over one retain, released here once.
        unsafe { CFRelease(self.0.as_ptr()) };
    }
}

/// Native macOS paste shortcut injector using Quartz CoreGraphics events.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacPasteInjector;

impl PasteInjectorBackend for MacPasteInjector {
    fn has_accessibility_permission(&self) -> bool {
        // Both queried live so System Settings toggles take effect immediately.
        // SAFETY: Pure read-only macOS TCC trust check.
        is_ax_trusted() || unsafe { CGPreflightPostEventAccess() }
    }

    fn send_paste_shortcut(&self) -> Result<PasteOutcome, PlatformError> {
        if !self.has_accessibility_permission() {
            return Ok(PasteOutcome::CopiedOnlyNoAccessibility);
        }
        // SAFETY: Both take no arguments and only read process and session state.
        let (on_main, secure_input) =
            unsafe { (pthread_main_np() != 0, IsSecureEventInputEnabled() != 0) };
        if !on_main {
            return Err(PlatformError::Unavailable(
                "the paste shortcut must be sent from the main thread".into(),
            ));
        }
        // Both exist before either is posted, so a failure cannot leave V held down.
        let (down, up) = paste_events(paste_key_code())?;
        // SAFETY: `down` and `up` are live keyboard events.
        unsafe {
            CGEventPost(CG_SESSION_EVENT_TAP, down.as_ptr());
            CGEventPost(CG_SESSION_EVENT_TAP, up.as_ptr());
        }
        Ok(if secure_input {
            PasteOutcome::PastedDuringSecureInput
        } else {
            PasteOutcome::Pasted
        })
    }
}

/// Key-down and key-up for `key_code` carrying Command and nothing else, even if the person is
/// still holding Shift from the shortcut that opened Shelf.
fn paste_events(key_code: u16) -> Result<(Owned, Owned), PlatformError> {
    let failed = || PlatformError::Unavailable("macOS could not create the paste event".into());
    // SAFETY: Create Rule: returns null or an owned event source.
    let source = unsafe { Owned::new(CGEventSourceCreate(CG_EVENT_SOURCE_STATE_PRIVATE)) }
        .ok_or_else(failed)?;
    let event = |key_down: bool| {
        // SAFETY: `source` is live. Create Rule: returns null or an owned event.
        let event = unsafe {
            Owned::new(CGEventCreateKeyboardEvent(
                source.as_ptr(),
                key_code,
                key_down,
            ))
        }
        .ok_or_else(failed)?;
        // SAFETY: `event` is a live keyboard event.
        unsafe { CGEventSetFlags(event.as_ptr(), COMMAND_FLAGS) };
        Ok::<_, PlatformError>(event)
    };
    Ok((event(true)?, event(false)?))
}

/// Cached resolved `⌘V` key code for the active keyboard input source ID and keyboard type.
struct CachedKeyCode {
    source_id: String,
    keyboard_type: u32,
    key_code: u16,
}

thread_local! {
    static PASTE_KEY_CACHE: RefCell<Option<CachedKeyCode>> = const { RefCell::new(None) };
}

/// Key that means `⌘V` in the current keyboard layout. Main thread only: Text Input Sources
/// aborts the process elsewhere.
fn paste_key_code() -> u16 {
    // SAFETY: Create Rule: returns null or an owned input source; callers are on the main thread.
    let current = unsafe { Owned::new(TISCopyCurrentKeyboardLayoutInputSource()) };
    // SAFETY: Reads a low-memory global; no arguments.
    let keyboard_type = u32::from(unsafe { LMGetKbdType() });
    let source_id = current.as_ref().and_then(input_source_id);

    if let Some(ref id) = source_id
        && let Some(cached) = PASTE_KEY_CACHE.with(|cell| {
            cell.borrow()
                .as_ref()
                .filter(|c| c.keyboard_type == keyboard_type && c.source_id == *id)
                .map(|c| c.key_code)
        })
    {
        return cached;
    }

    let resolved = current
        .as_ref()
        .and_then(command_v_key)
        .or_else(|| {
            // For layouts with no Latin letters even under Command.
            // SAFETY: Create Rule: returns null or an owned input source on the main thread.
            let ascii =
                unsafe { Owned::new(TISCopyCurrentASCIICapableKeyboardLayoutInputSource()) };
            ascii.as_ref().and_then(command_v_key)
        })
        .unwrap_or(KVK_ANSI_V);

    if let Some(id) = source_id {
        PASTE_KEY_CACHE.with(|cell| {
            *cell.borrow_mut() = Some(CachedKeyCode {
                source_id: id,
                keyboard_type,
                key_code: resolved,
            });
        });
    }
    resolved
}

fn input_source_id(source: &Owned) -> Option<String> {
    // SAFETY: `source` is a live input source and the key is a constant `CFStringRef`.
    let raw = unsafe { TISGetInputSourceProperty(source.as_ptr(), kTISPropertyInputSourceID) };
    // SAFETY: `raw` is null or a live `CFStringRef` borrowed from `source`.
    unsafe { cf_value_to_string(raw) }
}

/// Finds the key that types `v` while Command is held in the layout `source`. Asking with Command
/// down matters for "Dvorak - QWERTY ⌘", which switches layout while it is held.
fn command_v_key(source: &Owned) -> Option<u16> {
    // SAFETY: `source` is a live input source. Get Rule: the data belongs to it, or is null for an
    // input source that is not a plain keyboard layout.
    let data =
        unsafe { TISGetInputSourceProperty(source.as_ptr(), kTISPropertyUnicodeKeyLayoutData) };
    if data.is_null() {
        return None;
    }
    // SAFETY: `data` is a `CFDataRef` holding a `UCKeyboardLayout`, alive as long as `source`.
    let layout: *const c_void = unsafe { CFDataGetBytePtr(data) }.cast();
    if layout.is_null() {
        return None;
    }
    // SAFETY: Reads a low-memory global; no arguments.
    let keyboard_type = u32::from(unsafe { LMGetKbdType() });
    // The usual key first, since some layouts reach V from two keys.
    std::iter::once(KVK_ANSI_V)
        .chain(0..=MAX_KEY_CODE)
        .find(|&key| {
            let mut dead_keys = 0u32;
            let mut len = 0usize;
            let mut out = [0u16; 4];
            // SAFETY: `layout` is a valid layout table, and the three out-pointers are live locals
            // with `out` holding as many units as `max_len` says.
            let status = unsafe {
                UCKeyTranslate(
                    layout,
                    key,
                    UC_KEY_ACTION_DOWN,
                    UC_COMMAND_STATE,
                    keyboard_type,
                    UC_NO_DEAD_KEYS,
                    &raw mut dead_keys,
                    out.len(),
                    &raw mut len,
                    out.as_mut_ptr(),
                )
            };
            status == 0 && len == 1 && matches!(out[0], 0x56 | 0x76)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune_objc::cf::NSString;
    use rune_objc::foundation::{NSArray, NSMutableDictionary};
    use rune_objc::retained::{Retained, autoreleasepool};

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventGetFlags(event: *const c_void) -> u64;
        fn CGEventGetIntegerValueField(event: *const c_void, field: u32) -> i64;
    }

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        fn TISCreateInputSourceList(filter: *const c_void, include_all: u8) -> *mut c_void;
    }

    /// `kCGKeyboardEventKeycode`.
    const KEYCODE_FIELD: u32 = 9;

    #[test]
    fn paste_events_carry_command_and_nothing_else() {
        let (down, up) = paste_events(47).unwrap();
        for event in [&down, &up] {
            // SAFETY: `event` is a live keyboard event.
            let (flags, key) = unsafe {
                (
                    CGEventGetFlags(event.as_ptr()),
                    CGEventGetIntegerValueField(event.as_ptr(), KEYCODE_FIELD),
                )
            };
            assert_eq!(flags, COMMAND_FLAGS);
            assert_eq!(key, 47);
        }
    }

    /// Reads layouts that ship with macOS. Selects none of them.
    #[test]
    fn command_v_is_found_by_layout_not_by_position() {
        autoreleasepool(|| {
            for (layout, key) in [
                ("US", 9),
                ("Irish", 9),
                ("French", 9),
                // V sits on the QWERTY period key.
                ("Dvorak", 47),
                // Dvorak letters, but QWERTY while Command is held.
                ("DVORAK-QWERTYCMD", 9),
                // No Latin letters at all until Command is held.
                ("Russian", 9),
                ("Greek", 9),
            ] {
                assert_eq!(
                    command_v_key(&installed_layout(layout)),
                    Some(key),
                    "{layout}"
                );
            }
        });
    }

    fn installed_layout(name: &str) -> Owned {
        let filter = NSMutableDictionary::with_capacity(1);
        let id = NSString::from_str(&format!("com.apple.keylayout.{name}"));
        // SAFETY: The key is a constant `CFStringRef`, `id` is a live string, and both are retained
        // by the dictionary. Create Rule: the list is owned here, or null when nothing matches.
        unsafe {
            filter.set_object_for_key(&*id.as_objc_ptr(), kTISPropertyInputSourceID.cast());
            let list = TISCreateInputSourceList(filter.as_ptr().cast(), 1);
            let list = Retained::<NSArray>::from_retained(list.cast()).unwrap();
            let source = list.object_at_index(0).unwrap();
            Owned::new(source.into_raw().cast()).unwrap()
        }
    }

    /// Needs a person. Open TextEdit with an empty document, run
    /// `cargo test -p shelf-platform --lib -- --ignored paste_lands_while_shift_is_held`, switch to
    /// TextEdit within three seconds and hold Shift and Command. The clipboard's text should appear
    /// once, pasted normally rather than with "Paste and Match Style" or another shortcut. The
    /// terminal needs Accessibility permission.
    #[test]
    #[ignore = "posts a real key press into whichever app is in front"]
    #[expect(
        clippy::disallowed_methods,
        reason = "home(time): gives a person time to act"
    )]
    fn paste_lands_while_shift_is_held() {
        std::thread::sleep(std::time::Duration::from_secs(3));
        let (down, up) = paste_events(KVK_ANSI_V).unwrap();
        // SAFETY: `down` and `up` are live keyboard events.
        unsafe {
            CGEventPost(CG_SESSION_EVENT_TAP, down.as_ptr());
            CGEventPost(CG_SESSION_EVENT_TAP, up.as_ptr());
        }
    }
}
