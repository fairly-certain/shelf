//! Portable OS boundary data types and traits shared across macOS, Linux, and deterministic
//! in-memory fake backends.

use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::PlatformError;

/// Internal pasteboard marker UTI stamped by Shelf UI and `shelf-cli` when writing to the OS
/// clipboard so the live watcher never re-ingests its own writes as duplicates.
pub const SHELF_INTERNAL_UTI: &str = "dev.fairlycertain.shelf.internal";

/// Under this a Chromium browser says which page something was copied on, and every backend reports
/// it, whatever it is called there. Never written: another app is not told where its user has been.
pub const SOURCE_URL_UTI: &str = "org.chromium.source-url";

/// Markers an app puts beside a secret or throwaway copy so clipboard tools leave it alone: the
/// `nspasteboard.org` concealed and transient types and their older equivalents.
///
/// Backends check these against the type names *before* pulling any bytes. This list must stay
/// within `shelf_core::privacy::SENSITIVE_UTIS`, which decides what is finally recorded.
pub const CONCEALED_UTIS: &[&str] = &[
    "org.nspasteboard.ConcealedType",
    "org.nspasteboard.TransientType",
    "com.agilebits.onepassword",
    "de.petermaurer.TransientPasteboardType",
    "com.typeit4me.clipping",
    "Pasteboard generator type",
];

/// Returns `true` when `uti` is one of [`CONCEALED_UTIS`].
#[must_use]
pub fn is_concealed_uti(uti: &str) -> bool {
    CONCEALED_UTIS.iter().any(|m| m.eq_ignore_ascii_case(uti))
}

/// Maximum payload size (64 MiB) read for any single pasteboard representation to prevent OOM
/// from malformed or gigantic clipboard copies.
pub const MAX_REPRESENTATION_BYTES: usize = 64 * 1024 * 1024;

/// Single pasteboard representation (Apple UTI + raw payload bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardRepresentation {
    pub uti: String,
    pub bytes: Vec<u8>,
}

/// Metadata for the currently focused OS application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveAppInfo {
    pub bundle_id: String,
    pub name: String,
    pub pid: i32,
    pub icon_png: Option<Vec<u8>>,
}

/// Focused-window metadata captured via OS Accessibility APIs alongside a clipboard copy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowContext {
    pub window_title: Option<String>,
    pub document_path: Option<String>,
    pub document_url: Option<String>,
    pub git_repo: Option<String>,
    pub git_branch: Option<String>,
}

impl WindowContext {
    /// Returns `true` when no window, document, URL, or Git fields are populated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.window_title.is_none()
            && self.document_path.is_none()
            && self.document_url.is_none()
            && self.git_repo.is_none()
            && self.git_branch.is_none()
    }
}

/// Source of a [`CaretBounds`] estimate, ordered from most precise to broadest fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaretSource {
    SelectedRange,
    AdjacentChar,
    FocusedElement,
    Window,
}

/// Screen-space rectangle (logical points) of the focused caret or best fallback anchor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaretBounds {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub source: CaretSource,
}

/// Why a type that was on the clipboard has no bytes in a [`ClipboardSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingReason {
    /// Larger than [`MAX_REPRESENTATION_BYTES`].
    TooLarge {
        /// Actual size, when the backend could learn it.
        byte_size: Option<u64>,
    },
    /// The source app did not hand the bytes over within the read budget.
    TimedOut,
    /// The OS refused access to the clipboard contents.
    Denied,
    /// The source app declared the type but supplied nothing for it (for example a file promise).
    NotProvided,
}

/// A type that was on the clipboard but could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingRepresentation {
    /// Index into [`ClipboardSnapshot::items`] of the item that declared the type.
    pub item_index: usize,
    pub uti: String,
    pub reason: MissingReason,
}

/// Complete multi-item pasteboard snapshot captured at one monotonic `change_count`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ClipboardSnapshot {
    pub change_count: i64,
    /// Pasteboard items in order; each item carries its UTIs in the source app's order.
    ///
    /// An item whose types are all in [`Self::missing`] stays here as an empty list, so indices
    /// always match the clipboard. When [`Self::is_internal`] or [`Self::is_concealed`] is set the
    /// items list type names only and every `bytes` is empty: nothing was read.
    ///
    /// Empty means the clipboard still held nothing after the backend waited for it. That can be a
    /// copy still being written, so look again rather than record `change_count` as handled.
    pub items: Vec<Vec<ClipboardRepresentation>>,
    /// Types that were on the clipboard but have no bytes here, and why.
    pub missing: Vec<MissingRepresentation>,
    pub source_app: Option<ActiveAppInfo>,
    /// Focused window, document, URL, and Git context captured alongside the copy, if available.
    pub window_context: Option<WindowContext>,
    /// `true` when [`SHELF_INTERNAL_UTI`] was present on the pasteboard.
    pub is_internal: bool,
    /// `true` when the source app marked the copy with one of [`CONCEALED_UTIS`].
    pub is_concealed: bool,
}

impl ClipboardSnapshot {
    /// Collects every UTI name across all pasteboard items, read or missing (used for
    /// privacy/concealed checks).
    #[must_use]
    pub fn all_utis(&self) -> Vec<&str> {
        self.items
            .iter()
            .flat_map(|item| item.iter().map(|rep| rep.uti.as_str()))
            .chain(self.missing.iter().map(|m| m.uti.as_str()))
            .collect()
    }
}

/// Splits any item that repeats a type, starting a new item at each repeat.
///
/// An OS pasteboard item holds one value per type, so writing a repeat would silently replace the
/// earlier one. Clips stored before Shelf kept item boundaries hold several files this way.
pub(crate) fn split_repeated_types<'a>(
    items: &[&'a [ClipboardRepresentation]],
) -> Vec<Vec<&'a ClipboardRepresentation>> {
    let mut out: Vec<Vec<&ClipboardRepresentation>> = Vec::with_capacity(items.len());
    for item in items {
        let mut current: Vec<&ClipboardRepresentation> = Vec::with_capacity(item.len());
        for rep in *item {
            if current.iter().any(|r| r.uti == rep.uti) {
                out.push(std::mem::take(&mut current));
            }
            current.push(rep);
        }
        if !current.is_empty() {
            out.push(current);
        }
    }
    out
}

/// Logical screen rectangle for docking the bottom shelf on the active display.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShelfBounds {
    /// Horizontal origin in logical points.
    pub x: f32,
    /// Vertical origin in logical points.
    pub y: f32,
    /// Shelf width in logical points.
    pub width: f32,
    /// Shelf height in logical points.
    pub height: f32,
    /// Display backing scale factor (e.g. `2.0` on Retina).
    pub scale_factor: f32,
}

/// Live filesystem metadata and optional Finder/QuickLook preview icon for a copied file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileQuickInfo {
    pub path: String,
    pub exists: bool,
    pub is_dir: bool,
    pub byte_size: Option<u64>,
    /// Last-modified time in Unix milliseconds.
    pub modified_at_ms: Option<u64>,
    pub thumb_png: Option<Vec<u8>>,
}

impl FileQuickInfo {
    /// Reads existence, size and modified time for `path`, without an icon.
    #[must_use]
    pub fn from_metadata(path: &Path) -> Self {
        let meta = std::fs::metadata(path).ok();
        Self {
            path: path.to_string_lossy().into_owned(),
            exists: meta.is_some(),
            is_dir: meta.as_ref().is_some_and(std::fs::Metadata::is_dir),
            byte_size: meta.as_ref().map(std::fs::Metadata::len),
            modified_at_ms: meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .and_then(|d| u64::try_from(d.as_millis()).ok()),
            thumb_png: None,
        }
    }
}

/// Result of attempting to inject a paste shortcut (`⌘V` / `Ctrl+V`) into the active app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteOutcome {
    /// Synthetic paste shortcut was posted to the previously focused application.
    Pasted,
    /// Clipboard was populated, but OS Accessibility permission is not yet granted so the user
    /// can press `⌘V` manually.
    CopiedOnlyNoAccessibility,
    /// The shortcut was posted while macOS secure keyboard input was on: a password field, or a
    /// terminal with Secure Keyboard Entry. The paste may not have landed, so say so rather than
    /// claim success.
    PastedDuringSecureInput,
}

/// OS clipboard read/write contract.
pub trait ClipboardBackend: Send {
    /// O(1) monotonic change counter (zero allocations when unchanged).
    fn change_count(&self) -> Result<i64, PlatformError>;

    /// Reads all current pasteboard items, representations, and frontmost source app metadata.
    ///
    /// Blocks while the source app supplies its data, up to a few seconds if it is stuck. Call it
    /// from a background thread, never from a UI thread.
    fn read_snapshot(&self) -> Result<ClipboardSnapshot, PlatformError>;

    /// Replaces the OS clipboard with `reps`, optionally stamping [`SHELF_INTERNAL_UTI`].
    /// Returns the new monotonic `change_count`.
    fn write_representations(
        &self,
        reps: &[ClipboardRepresentation],
        mark_internal: bool,
    ) -> Result<i64, PlatformError>;

    /// Replaces the OS clipboard with several pasteboard items, keeping each item's
    /// representations together (three copied files stay three files).
    ///
    /// Backends whose clipboard has no notion of items flatten them in order.
    fn write_items(
        &self,
        items: &[Vec<ClipboardRepresentation>],
        mark_internal: bool,
    ) -> Result<i64, PlatformError> {
        self.write_representations(&items.concat(), mark_internal)
    }

    /// Fast path to write plain UTF-8 text to the OS clipboard.
    fn write_plain_text(&self, text: &str, mark_internal: bool) -> Result<i64, PlatformError> {
        let rep = ClipboardRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: text.as_bytes().to_vec(),
        };
        self.write_representations(&[rep], mark_internal)
    }

    /// Writes sensitive UTF-8 text (such as a one-time pairing URL) marked both concealed and
    /// internal so Shelf and third-party clipboard managers skip recording it.
    fn write_concealed_plain_text(&self, text: &str) -> Result<i64, PlatformError> {
        let reps = [
            ClipboardRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: text.as_bytes().to_vec(),
            },
            ClipboardRepresentation {
                uti: "org.nspasteboard.ConcealedType".to_owned(),
                bytes: Vec::new(),
            },
        ];
        self.write_representations(&reps, true)
    }
}

/// Active application inspection and focus restoration contract.
pub trait ActiveAppBackend: Send {
    /// Returns metadata for the frontmost application if available.
    fn frontmost_app(&self) -> Option<ActiveAppInfo>;

    /// Process ID of the frontmost application, without its name or icon. Called on the hotkey and
    /// paste paths, so implementations must not touch icons.
    ///
    /// On macOS call it from the main thread: AppKit refreshes the answer as the main run loop
    /// turns. A non-activating panel does not change the front app, so hide it before treating a
    /// match as "the keyboard is back in the target".
    fn frontmost_pid(&self) -> Option<i32> {
        self.frontmost_app().map(|app| app.pid)
    }

    /// Restores OS focus to `pid` (used after dismissing Shelf before posting `⌘V`).
    fn activate_pid(&self, pid: i32) -> Result<(), PlatformError>;

    /// Queries focused-window metadata (title, document path, URL, Git repo/branch) for `pid`.
    ///
    /// Implementations must enforce a bounded timeout and skip queries when Accessibility
    /// permission is not granted.
    fn frontmost_context(&self, pid: i32) -> WindowContext {
        let _ = pid;
        WindowContext::default()
    }

    /// Queries the screen-space bounds of the focused text caret (or best fallback) in `pid`.
    ///
    /// Implementations must enforce a short timeout so opening Shelf never stalls.
    fn focused_caret_bounds(&self, pid: i32) -> Option<CaretBounds> {
        let _ = pid;
        None
    }
}

/// Synthetic paste injection and OS Accessibility permission contract.
pub trait PasteInjectorBackend: Send {
    /// Returns `true` if the OS allows posting synthetic keyboard events.
    fn has_accessibility_permission(&self) -> bool;

    /// Posts the OS paste shortcut (`⌘V` on macOS) or reports [`PasteOutcome::CopiedOnlyNoAccessibility`].
    ///
    /// It goes to whichever app has the keyboard, so check [`ActiveAppBackend::frontmost_pid`]
    /// immediately before. On macOS call it from the main thread, which the keyboard layout lookup
    /// requires.
    fn send_paste_shortcut(&self) -> Result<PasteOutcome, PlatformError>;

    /// Tells the person that the clip is on the clipboard and the paste shortcut is theirs to press.
    /// Only for desktops where Shelf cannot say so in a window without taking the keyboard.
    fn ask_to_paste(&self) {}
}

/// A key that went down or came up. A held key repeating is neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyMove {
    /// Milliseconds since the machine started.
    pub at_ms: u64,
    /// Platform keycode (e.g. X11 keycode on Linux).
    pub keycode: u32,
    pub down: bool,
    pub is_modifier: bool,
}

/// Tells real key presses from a held key repeating, while Shelf has the keyboard.
pub trait KeyWatchBackend: Send {
    /// Starts or stops watching. Returns whether key moves will be reported.
    fn watch_keys(&self, on: bool) -> bool;

    /// What moved since the last call.
    fn take_key_moves(&self) -> Vec<KeyMove>;

    /// Returns `Some(true)` if any of `keycodes` is physically held down right now, `Some(false)`
    /// if none are, or `None` when the backend cannot query live key state.
    fn is_any_keycode_down(&self, keycodes: &[u32]) -> Option<bool> {
        let _ = keycodes;
        None
    }
}

/// Active display bottom-docking geometry contract.
pub trait DisplayGeometryBackend: Send {
    /// Computes the full-width bottom shelf bounds on the active display containing the cursor.
    fn active_shelf_bounds(&self, shelf_height: f32) -> ShelfBounds;

    /// Returns the full visible work area of the active display in top-left logical coordinates
    /// matching Rune (`x`, `y`, `width`, `height`, `scale_factor`).
    fn active_work_area(&self) -> ShelfBounds;
}

/// Local file status and thumbnail/icon lookup contract.
pub trait FilePreviewBackend: Send {
    /// Checks live existence, size, modified time, directory flag, and optional thumbnail/icon PNG for `path`.
    fn inspect_file(&self, path: &Path) -> FileQuickInfo;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A marker known here but not to the privacy policy would drop a clip Shelf means to keep.
    #[test]
    fn every_concealed_marker_is_one_the_privacy_policy_skips() {
        use shelf_core::{CaptureDecision, PrivacyPolicy};
        for uti in CONCEALED_UTIS {
            assert_eq!(
                PrivacyPolicy::empty().evaluate(None, &[uti]),
                CaptureDecision::Skip,
                "{uti}"
            );
        }
    }

    #[test]
    fn repeated_types_become_separate_items_in_order() {
        let rep = |uti: &str, b: &str| ClipboardRepresentation {
            uti: uti.into(),
            bytes: b.into(),
        };
        let flat = [
            rep("public.file-url", "a"),
            rep("public.utf8-plain-text", "a"),
            rep("public.file-url", "b"),
            rep("public.file-url", "c"),
        ];
        let split = split_repeated_types(&[&flat, &[], &flat[..2]]);
        let shape: Vec<Vec<&str>> = split
            .iter()
            .map(|i| i.iter().map(|r| r.uti.as_str()).collect())
            .collect();
        assert_eq!(
            shape,
            [
                vec!["public.file-url", "public.utf8-plain-text"],
                vec!["public.file-url"],
                vec!["public.file-url"],
                vec!["public.file-url", "public.utf8-plain-text"],
            ]
        );
    }
}
