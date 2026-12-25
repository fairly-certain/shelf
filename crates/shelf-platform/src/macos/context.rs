//! Fast, strictly bounded macOS Accessibility queries for focused-window context and caret bounds.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::path::Path;
use std::ptr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::git::resolve_git_context;
use crate::macos::inject::{Owned, is_ax_trusted};
use crate::traits::{CaretBounds, CaretSource, WindowContext};

/// Hard messaging timeout for window/document context reads (50 ms).
const CONTEXT_TIMEOUT_SECS: f32 = 0.05;
/// Hard messaging timeout for caret bounds probes on panel open (3 ms).
const CARET_TIMEOUT_SECS: f32 = 0.003;
/// Hard total wall-clock budget for all caret bounds AX IPC steps combined (3 ms).
const CARET_TOTAL_BUDGET: Duration = Duration::from_millis(3);
/// Maximum UTF-8 bytes copied from any single AX string attribute.
const MAX_ATTR_BYTES: usize = 4096;

/// `kCFStringEncodingUTF8`.
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
/// `kAXErrorSuccess`.
const AX_ERROR_SUCCESS: i32 = 0;

/// `kAXValueCGPointType`.
const AX_VALUE_CGPOINT: u32 = 1;
/// `kAXValueCGSizeType`.
const AX_VALUE_CGSIZE: u32 = 2;
/// `kAXValueCGRectType`.
const AX_VALUE_CGRECT: u32 = 3;
/// `kAXValueCFRangeType`.
const AX_VALUE_CFRANGE: u32 = 4;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CFRange {
    location: isize,
    length: isize,
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementCreateApplication(pid: i32) -> *mut c_void;
    fn AXUIElementSetMessagingTimeout(element: *mut c_void, timeout_in_seconds: f32) -> i32;
    fn AXUIElementCopyAttributeValue(
        element: *mut c_void,
        attribute: *const c_void,
        value: *mut *const c_void,
    ) -> i32;
    fn AXUIElementCopyParameterizedAttributeValue(
        element: *mut c_void,
        parameterized_attribute: *const c_void,
        parameter: *const c_void,
        result: *mut *const c_void,
    ) -> i32;
    fn AXUIElementGetTypeID() -> usize;
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetType(value: *const c_void) -> u32;
    fn AXValueGetValue(value: *const c_void, the_type: u32, value_ptr: *mut c_void) -> u8;
    fn AXValueCreate(the_type: u32, value_ptr: *const c_void) -> *mut c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFURLGetTypeID() -> usize;
    fn CFURLGetString(url: *const c_void) -> *const c_void;
    fn CFStringCreateWithBytes(
        alloc: *const c_void,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external_representation: u8,
    ) -> *mut c_void;
    fn CFStringGetLength(the_string: *const c_void) -> isize;
    fn CFStringGetCStringPtr(the_string: *const c_void, encoding: u32) -> *const u8;
    fn CFStringGetBytes(
        the_string: *const c_void,
        range: CFRange,
        encoding: u32,
        loss_byte: u8,
        is_external_representation: u8,
        buffer: *mut u8,
        max_buf_len: isize,
        used_buf_len: *mut isize,
    ) -> isize;
}

/// Wrapper for an immortal `CFStringRef` created once via `OnceLock`.
#[derive(Clone, Copy)]
struct StaticCfString(usize);

impl StaticCfString {
    fn get(cell: &'static OnceLock<Self>, name: &'static str) -> *const c_void {
        let entry = cell.get_or_init(|| {
            // SAFETY: `name` is valid UTF-8 and lives for `'static`. Passing null allocator uses
            // the default allocator. The returned object is intentionally leaked for process life.
            let raw = unsafe {
                CFStringCreateWithBytes(
                    ptr::null(),
                    name.as_ptr(),
                    isize::try_from(name.len()).unwrap_or(0),
                    CF_STRING_ENCODING_UTF8,
                    0,
                )
            };
            Self(raw as usize)
        });
        entry.0 as *const c_void
    }
}

macro_rules! ax_attr {
    ($fn_name:ident, $value:literal) => {
        fn $fn_name() -> *const c_void {
            static CELL: OnceLock<StaticCfString> = OnceLock::new();
            StaticCfString::get(&CELL, $value)
        }
    };
}

ax_attr!(attr_focused_window, "AXFocusedWindow");
ax_attr!(attr_focused_ui_element, "AXFocusedUIElement");
ax_attr!(attr_title, "AXTitle");
ax_attr!(attr_document, "AXDocument");
ax_attr!(attr_url, "AXURL");
ax_attr!(attr_selected_text_range, "AXSelectedTextRange");
ax_attr!(attr_bounds_for_range, "AXBoundsForRange");
ax_attr!(attr_position, "AXPosition");
ax_attr!(attr_size, "AXSize");

/// Queries focused-window title, document path, URL, and Git repo/branch for `pid`.
///
/// Returns immediately without calling any Accessibility attribute API when Accessibility
/// permission is not granted.
pub(crate) fn frontmost_context(pid: i32) -> WindowContext {
    if pid <= 0 || !is_ax_trusted() {
        return WindowContext::default();
    }
    let Some(app_el) = create_app_element(pid, CONTEXT_TIMEOUT_SECS) else {
        return WindowContext::default();
    };
    let Some(window_el) = copy_element_attr(&app_el, attr_focused_window(), CONTEXT_TIMEOUT_SECS)
    else {
        return WindowContext::default();
    };

    let window_title = copy_string_attr(&window_el, attr_title());
    let mut ctx = WindowContext {
        window_title,
        ..WindowContext::default()
    };

    if let Some(doc_raw) = copy_string_attr(&window_el, attr_document()) {
        apply_document_value(&doc_raw, &mut ctx);
    }
    if (ctx.document_url.is_none() || ctx.document_path.is_none())
        && let Some(url_raw) = copy_string_attr(&window_el, attr_url())
    {
        apply_url_value(&url_raw, &mut ctx);
    }

    if let Some(ref doc_path) = ctx.document_path {
        let (repo, branch) = resolve_git_context(Path::new(doc_path));
        ctx.git_repo = repo;
        ctx.git_branch = branch;
    }

    ctx
}

/// Probes screen-space caret bounds in `pid` with a hard 3 ms total wall-clock budget and
/// per-call messaging timeout.
///
/// Fallback order: `SelectedRange` -> `AdjacentChar` -> `FocusedElement` -> `Window`.
pub(crate) fn focused_caret_bounds(pid: i32) -> Option<CaretBounds> {
    if pid <= 0 || !is_ax_trusted() {
        return None;
    }
    let deadline = caret_deadline();
    let app_el = create_app_element(pid, CARET_TIMEOUT_SECS)?;

    if deadline_reached(deadline) {
        return None;
    }
    if let Some(focused_el) =
        copy_element_attr(&app_el, attr_focused_ui_element(), CARET_TIMEOUT_SECS)
    {
        if deadline_reached(deadline) {
            return None;
        }
        if let Some(range) = copy_range_attr(&focused_el, attr_selected_text_range()) {
            if deadline_reached(deadline) {
                return None;
            }
            if let Some(rect) = copy_bounds_for_range(&focused_el, range)
                && is_valid_caret_rect(rect)
            {
                return Some(to_caret_bounds(rect, CaretSource::SelectedRange));
            }
            if range.length == 0 {
                let candidates = [
                    (range.location > 0).then_some(CFRange {
                        location: range.location - 1,
                        length: 1,
                    }),
                    Some(CFRange {
                        location: range.location,
                        length: 1,
                    }),
                ];
                for candidate in candidates.into_iter().flatten() {
                    if deadline_reached(deadline) {
                        return None;
                    }
                    if let Some(rect) = copy_bounds_for_range(&focused_el, candidate)
                        && is_valid_box_rect(rect)
                    {
                        return Some(to_caret_bounds(rect, CaretSource::AdjacentChar));
                    }
                }
            }
        }

        if deadline_reached(deadline) {
            return None;
        }
        if let Some(rect) = copy_element_rect(&focused_el, deadline)
            && is_valid_box_rect(rect)
        {
            return Some(to_caret_bounds(rect, CaretSource::FocusedElement));
        }
    }

    if deadline_reached(deadline) {
        return None;
    }
    let window_el = copy_element_attr(&app_el, attr_focused_window(), CARET_TIMEOUT_SECS)?;
    if deadline_reached(deadline) {
        return None;
    }
    let rect = copy_element_rect(&window_el, deadline)?;
    is_valid_box_rect(rect).then(|| to_caret_bounds(rect, CaretSource::Window))
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(time): enforces hard 3 ms wall-clock budget across AX IPC calls"
)]
fn caret_deadline() -> Instant {
    Instant::now() + CARET_TOTAL_BUDGET
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(time): checks hard 3 ms wall-clock budget before each AX IPC step"
)]
fn deadline_reached(deadline: Instant) -> bool {
    Instant::now() >= deadline
}

fn create_app_element(pid: i32, timeout_secs: f32) -> Option<Owned> {
    // SAFETY: `AXUIElementCreateApplication` follows the Create Rule (returns null or +1
    // retained `AXUIElementRef`).
    let el = unsafe { Owned::new(AXUIElementCreateApplication(pid))? };
    // SAFETY: `el` is a live `AXUIElementRef`.
    let _ = unsafe { AXUIElementSetMessagingTimeout(el.as_ptr(), timeout_secs) };
    Some(el)
}

fn copy_attr(el: &Owned, attr: *const c_void) -> Option<Owned> {
    if attr.is_null() {
        return None;
    }
    let mut out: *const c_void = ptr::null();
    // SAFETY: `el` is a live `AXUIElementRef`, `attr` is a non-null immortal `CFStringRef`, and
    // `out` receives a +1 retained `CFTypeRef` on `AX_ERROR_SUCCESS`.
    let status = unsafe { AXUIElementCopyAttributeValue(el.as_ptr(), attr, &raw mut out) };
    if status != AX_ERROR_SUCCESS {
        return None;
    }
    // SAFETY: On success `out` is owned by the caller (Create Rule).
    unsafe { Owned::new(out.cast_mut()) }
}

fn copy_element_attr(el: &Owned, attr: *const c_void, timeout_secs: f32) -> Option<Owned> {
    let child = copy_attr(el, attr)?;
    // SAFETY: `child` is a live `CFTypeRef`; check its CoreFoundation type before treating it as
    // an `AXUIElementRef`.
    let is_element = unsafe { CFGetTypeID(child.as_ptr()) == AXUIElementGetTypeID() };
    if !is_element {
        return None;
    }
    // SAFETY: Verified `AXUIElementRef` above.
    let _ = unsafe { AXUIElementSetMessagingTimeout(child.as_ptr(), timeout_secs) };
    Some(child)
}

fn copy_string_attr(el: &Owned, attr: *const c_void) -> Option<String> {
    let value = copy_attr(el, attr)?;
    // SAFETY: `value` is a live `CFTypeRef`.
    let text = unsafe { cf_value_to_string(value.as_ptr()) }?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Converts a live `CFStringRef` or `CFURLRef` into a UTF-8 `String` bounded to
/// [`MAX_ATTR_BYTES`].
///
/// # Safety
///
/// `value` must be a valid, live CoreFoundation object pointer.
pub(super) unsafe fn cf_value_to_string(value: *const c_void) -> Option<String> {
    if value.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `value` is a live `CFTypeRef`.
    let type_id = unsafe { CFGetTypeID(value) };
    // SAFETY: Pure type-id lookup.
    let str_ptr = if type_id == unsafe { CFStringGetTypeID() } {
        value
    } else if type_id == unsafe { CFURLGetTypeID() } {
        // SAFETY: Verified `CFURLRef` above before calling `CFURLGetString` (Get Rule, lives with
        // `value`).
        let s = unsafe { CFURLGetString(value) };
        if s.is_null() {
            return None;
        }
        s
    } else {
        return None;
    };

    // Fast zero-copy check for ASCII/UTF-8 backed CFStrings.
    // SAFETY: `str_ptr` is a verified live `CFStringRef`.
    let c_ptr = unsafe { CFStringGetCStringPtr(str_ptr, CF_STRING_ENCODING_UTF8) };
    if !c_ptr.is_null() {
        // SAFETY: `CFStringGetCStringPtr` returns a NUL-terminated UTF-8 C string borrowing
        // `str_ptr`. Bound scanning to `MAX_ATTR_BYTES`.
        let bytes = unsafe {
            let mut len = 0usize;
            while len < MAX_ATTR_BYTES && *c_ptr.add(len) != 0 {
                len += 1;
            }
            std::slice::from_raw_parts(c_ptr, len)
        };
        if let Ok(s) = std::str::from_utf8(bytes) {
            return Some(s.to_owned());
        }
    }

    // SAFETY: `str_ptr` is a verified live `CFStringRef`.
    let utf16_len = unsafe { CFStringGetLength(str_ptr) };
    if utf16_len <= 0 {
        return None;
    }
    let range = CFRange {
        location: 0,
        length: utf16_len,
    };
    let cap = usize::try_from(utf16_len)
        .unwrap_or(MAX_ATTR_BYTES)
        .saturating_mul(3)
        .min(MAX_ATTR_BYTES);
    let mut buf = vec![0u8; cap];
    let mut used: isize = 0;
    // SAFETY: `str_ptr` is a live `CFStringRef`, `buf` is writable for `cap` bytes, and `used` is
    // a live out-parameter.
    unsafe {
        CFStringGetBytes(
            str_ptr,
            range,
            CF_STRING_ENCODING_UTF8,
            0,
            0,
            buf.as_mut_ptr(),
            isize::try_from(cap).unwrap_or(0),
            &raw mut used,
        );
    }
    let used_len = usize::try_from(used).ok()?.min(buf.len());
    buf.truncate(used_len);
    String::from_utf8(buf).ok()
}

fn copy_range_attr(el: &Owned, attr: *const c_void) -> Option<CFRange> {
    let val = copy_attr(el, attr)?;
    // SAFETY: Verify `AXValueRef` and `CFRange` type before unboxing.
    unsafe {
        if CFGetTypeID(val.as_ptr()) != AXValueGetTypeID()
            || AXValueGetType(val.as_ptr()) != AX_VALUE_CFRANGE
        {
            return None;
        }
        let mut range = CFRange::default();
        let ok = AXValueGetValue(
            val.as_ptr(),
            AX_VALUE_CFRANGE,
            (&raw mut range).cast::<c_void>(),
        );
        (ok != 0 && range.location >= 0 && range.length >= 0).then_some(range)
    }
}

fn copy_bounds_for_range(el: &Owned, range: CFRange) -> Option<CGRect> {
    // SAFETY: `AXValueCreate` follows the Create Rule and copies `range` by value.
    let param = unsafe {
        Owned::new(AXValueCreate(
            AX_VALUE_CFRANGE,
            (&raw const range).cast::<c_void>(),
        ))?
    };
    let mut out: *const c_void = ptr::null();
    // SAFETY: `el` and `param` are live, attribute is an immortal `CFStringRef`, and `out`
    // receives a +1 retained `CFTypeRef` on success.
    let status = unsafe {
        AXUIElementCopyParameterizedAttributeValue(
            el.as_ptr(),
            attr_bounds_for_range(),
            param.as_ptr(),
            &raw mut out,
        )
    };
    if status != AX_ERROR_SUCCESS {
        return None;
    }
    // SAFETY: On success `out` is owned by the caller.
    let val = unsafe { Owned::new(out.cast_mut())? };
    // SAFETY: Verify `AXValueRef` and `CGRect` type before unboxing.
    unsafe {
        if CFGetTypeID(val.as_ptr()) != AXValueGetTypeID()
            || AXValueGetType(val.as_ptr()) != AX_VALUE_CGRECT
        {
            return None;
        }
        let mut rect = CGRect::default();
        let ok = AXValueGetValue(
            val.as_ptr(),
            AX_VALUE_CGRECT,
            (&raw mut rect).cast::<c_void>(),
        );
        (ok != 0).then_some(rect)
    }
}

fn copy_element_rect(el: &Owned, deadline: Instant) -> Option<CGRect> {
    if deadline_reached(deadline) {
        return None;
    }
    let pos_val = copy_attr(el, attr_position())?;
    if deadline_reached(deadline) {
        return None;
    }
    let size_val = copy_attr(el, attr_size())?;
    // SAFETY: Verify both are `AXValueRef` with the expected value types before unboxing.
    unsafe {
        if CFGetTypeID(pos_val.as_ptr()) != AXValueGetTypeID()
            || AXValueGetType(pos_val.as_ptr()) != AX_VALUE_CGPOINT
            || CFGetTypeID(size_val.as_ptr()) != AXValueGetTypeID()
            || AXValueGetType(size_val.as_ptr()) != AX_VALUE_CGSIZE
        {
            return None;
        }
        let mut origin = CGPoint::default();
        let mut size = CGSize::default();
        let ok_pos = AXValueGetValue(
            pos_val.as_ptr(),
            AX_VALUE_CGPOINT,
            (&raw mut origin).cast::<c_void>(),
        );
        let ok_size = AXValueGetValue(
            size_val.as_ptr(),
            AX_VALUE_CGSIZE,
            (&raw mut size).cast::<c_void>(),
        );
        (ok_pos != 0 && ok_size != 0).then_some(CGRect { origin, size })
    }
}

fn is_finite_rect(rect: CGRect) -> bool {
    rect.origin.x.is_finite()
        && rect.origin.y.is_finite()
        && rect.size.width.is_finite()
        && rect.size.height.is_finite()
}

/// Collapsed insertion carets commonly have `width == 0.0` (or `1.0`) and positive line height.
fn is_valid_caret_rect(rect: CGRect) -> bool {
    is_finite_rect(rect) && rect.size.width >= 0.0 && rect.size.height > 0.0
}

/// Non-caret rectangles (character, focused element, window) must have strictly positive area.
fn is_valid_box_rect(rect: CGRect) -> bool {
    is_finite_rect(rect) && rect.size.width > 0.0 && rect.size.height > 0.0
}

#[allow(clippy::cast_possible_truncation)]
fn to_caret_bounds(rect: CGRect, source: CaretSource) -> CaretBounds {
    CaretBounds {
        x: rect.origin.x as f32,
        y: rect.origin.y as f32,
        width: rect.size.width as f32,
        height: rect.size.height as f32,
        source,
    }
}

fn apply_document_value(raw: &str, ctx: &mut WindowContext) {
    if is_web_url(raw) {
        ctx.document_url = Some(raw.to_owned());
    } else if let Some(path) = file_url_to_path(raw) {
        ctx.document_path = Some(path);
    } else if raw.starts_with('/') {
        ctx.document_path = Some(raw.to_owned());
    }
}

fn apply_url_value(raw: &str, ctx: &mut WindowContext) {
    if is_web_url(raw) {
        if ctx.document_url.is_none() {
            ctx.document_url = Some(raw.to_owned());
        }
    } else if ctx.document_path.is_none()
        && let Some(path) = file_url_to_path(raw)
    {
        ctx.document_path = Some(path);
    }
}

fn is_web_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

/// Decodes a `file://` URL (with optional `localhost` host) into a POSIX filesystem path.
fn file_url_to_path(url: &str) -> Option<String> {
    let rest = url.strip_prefix("file://")?;
    let rest = if rest.starts_with("localhost/") {
        &rest["localhost".len()..]
    } else {
        rest
    };
    let without_suffix = rest.split(['?', '#']).next()?;
    let decoded = percent_decode_utf8(without_suffix)?;
    decoded.starts_with('/').then_some(decoded)
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_nibble(bytes[i + 1]);
            let lo = hex_nibble(bytes[i + 2]);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_file_urls_and_classifies_web_urls() {
        assert_eq!(
            file_url_to_path("file:///Users/me/My%20Project/main.rs"),
            Some("/Users/me/My Project/main.rs".to_owned())
        );
        assert_eq!(
            file_url_to_path("file://localhost/tmp/caf%C3%A9.md#heading"),
            Some("/tmp/café.md".to_owned())
        );
        assert_eq!(file_url_to_path("https://example.com/a"), None);

        let mut ctx = WindowContext::default();
        apply_document_value("file:///Users/me/doc.txt", &mut ctx);
        apply_url_value("https://example.com/page", &mut ctx);
        assert_eq!(ctx.document_path.as_deref(), Some("/Users/me/doc.txt"));
        assert_eq!(
            ctx.document_url.as_deref(),
            Some("https://example.com/page")
        );

        let mut web = WindowContext::default();
        apply_document_value("https://news.ycombinator.com/", &mut web);
        assert_eq!(web.document_path, None);
        assert_eq!(
            web.document_url.as_deref(),
            Some("https://news.ycombinator.com/")
        );
    }

    #[test]
    fn validates_caret_and_box_rects() {
        let collapsed = CGRect {
            origin: CGPoint { x: 100.0, y: 200.0 },
            size: CGSize {
                width: 0.0,
                height: 18.0,
            },
        };
        assert!(is_valid_caret_rect(collapsed));
        assert!(!is_valid_box_rect(collapsed));

        let zero = CGRect::default();
        assert!(!is_valid_caret_rect(zero));
        assert!(!is_valid_box_rect(zero));

        let negative_screen = CGRect {
            origin: CGPoint {
                x: -1200.0,
                y: -300.0,
            },
            size: CGSize {
                width: 12.0,
                height: 20.0,
            },
        };
        assert!(is_valid_caret_rect(negative_screen));
        assert!(is_valid_box_rect(negative_screen));

        let nan_rect = CGRect {
            origin: CGPoint {
                x: f64::NAN,
                y: 0.0,
            },
            size: CGSize {
                width: 10.0,
                height: 10.0,
            },
        };
        assert!(!is_valid_caret_rect(nan_rect));
    }

    #[test]
    fn invalid_pids_return_immediately() {
        assert_eq!(frontmost_context(0), WindowContext::default());
        assert_eq!(frontmost_context(-1), WindowContext::default());
        assert_eq!(focused_caret_bounds(0), None);
        assert_eq!(focused_caret_bounds(-1), None);
    }

    #[test]
    fn cf_value_to_string_reads_utf8_and_bounds_length() {
        let s = "hello café — Shelf";
        // SAFETY: Valid UTF-8 literal; wrapped immediately in `Owned`.
        let cf = unsafe {
            Owned::new(CFStringCreateWithBytes(
                ptr::null(),
                s.as_ptr(),
                isize::try_from(s.len()).unwrap(),
                CF_STRING_ENCODING_UTF8,
                0,
            ))
        }
        .unwrap();
        // SAFETY: `cf` is a live `CFStringRef`.
        let decoded = unsafe { cf_value_to_string(cf.as_ptr()) };
        assert_eq!(decoded.as_deref(), Some(s));
    }

    #[test]
    #[ignore = "prints live macOS AX and Git resolution timings"]
    #[expect(
        clippy::disallowed_methods,
        reason = "home(time): manual latency probe for live macOS AX calls"
    )]
    fn measure_context_and_git_latency() {
        use crate::macos::workspace::MacWorkspace;
        use crate::traits::ActiveAppBackend;
        use std::time::Instant;

        let cold_trust_t0 = Instant::now();
        let trusted = is_ax_trusted();
        let cold_trust_us = cold_trust_t0.elapsed().as_nanos() as f64 / 1000.0;

        let warm_trust_t0 = Instant::now();
        let _ = is_ax_trusted();
        let warm_trust_us = warm_trust_t0.elapsed().as_nanos() as f64 / 1000.0;

        let pid = MacWorkspace.frontmost_pid().unwrap_or(0);
        let ctx_t0 = Instant::now();
        let ctx = frontmost_context(pid);
        let ctx_us = ctx_t0.elapsed().as_nanos() as f64 / 1000.0;

        let caret_t0 = Instant::now();
        let caret = focused_caret_bounds(pid);
        let caret_us = caret_t0.elapsed().as_nanos() as f64 / 1000.0;

        let self_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/macos/context.rs");
        let git_t0 = Instant::now();
        let git = resolve_git_context(&self_path);
        let git_us = git_t0.elapsed().as_nanos() as f64 / 1000.0;

        eprintln!(
            "trusted={trusted} cold_trust={cold_trust_us:.2}us warm_trust={warm_trust_us:.2}us pid={pid} frontmost_context={ctx_us:.2}us ({ctx:?}) caret={caret_us:.2}us ({caret:?}) resolve_git_context={git_us:.2}us ({git:?})"
        );
    }
}
