//! Portable OS boundary data types and traits shared across macOS, Linux, and deterministic
//! in-memory fake backends.

use std::path::Path;

use crate::PlatformError;

/// Internal pasteboard marker UTI stamped by Shelf UI and `shelf-cli` when writing to the OS
/// clipboard so the live watcher never re-ingests its own writes as duplicates.
pub const SHELF_INTERNAL_UTI: &str = "dev.fairlycertain.shelf.internal";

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

/// Complete multi-item pasteboard snapshot captured at one monotonic `change_count`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardSnapshot {
    pub change_count: i64,
    /// Pasteboard items in canonical order; each item carries its UTIs in order.
    pub items: Vec<Vec<ClipboardRepresentation>>,
    pub source_app: Option<ActiveAppInfo>,
    /// `true` when [`SHELF_INTERNAL_UTI`] was present on the pasteboard.
    pub is_internal: bool,
}

impl ClipboardSnapshot {
    /// Collects every UTI name across all pasteboard items (used for privacy/concealed checks).
    #[must_use]
    pub fn all_utis(&self) -> Vec<&str> {
        self.items
            .iter()
            .flat_map(|item| item.iter().map(|rep| rep.uti.as_str()))
            .collect()
    }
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
    pub thumb_png: Option<Vec<u8>>,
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
}

/// Active application inspection and focus restoration contract.
pub trait ActiveAppBackend: Send {
    /// Returns metadata for the frontmost application if available.
    fn frontmost_app(&self) -> Option<ActiveAppInfo>;

    /// Process ID of the frontmost application, without its name or icon. Called on the hotkey and
    /// paste paths, so implementations must not touch icons.
    fn frontmost_pid(&self) -> Option<i32> {
        self.frontmost_app().map(|app| app.pid)
    }

    /// Restores OS focus to `pid` (used after dismissing Shelf before posting `⌘V`).
    fn activate_pid(&self, pid: i32) -> Result<(), PlatformError>;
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
}

/// Active display bottom-docking geometry contract.
pub trait DisplayGeometryBackend: Send {
    /// Computes the full-width bottom shelf bounds on the active display containing the cursor.
    fn active_shelf_bounds(&self, shelf_height: f32) -> ShelfBounds;
}

/// Local file status and thumbnail/icon lookup contract.
pub trait FilePreviewBackend: Send {
    /// Checks live existence, size, directory flag, and optional thumbnail/icon PNG for `path`.
    fn inspect_file(&self, path: &Path) -> FileQuickInfo;
}
