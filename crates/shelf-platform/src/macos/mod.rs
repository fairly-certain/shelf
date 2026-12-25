//! Native macOS platform backend (`AppKit`, `Foundation`, `CoreGraphics`, `ApplicationServices`).

pub mod clipboard;
mod context;
pub mod display;
pub(crate) mod helper;
mod icon;
pub mod inject;
mod snapshot;
mod wire;
pub mod workspace;

use std::path::Path;

use crate::PlatformError;
use crate::traits::{
    ActiveAppBackend, ActiveAppInfo, CaretBounds, ClipboardBackend, ClipboardRepresentation,
    ClipboardSnapshot, DisplayGeometryBackend, FilePreviewBackend, FileQuickInfo,
    PasteInjectorBackend, PasteOutcome, ShelfBounds, WindowContext,
};

pub use clipboard::MacClipboard;
pub use display::MacDisplayGeometry;
pub use inject::MacPasteInjector;
pub use workspace::MacWorkspace;

/// Combined native macOS platform facade implementing all Shelf OS boundary traits.
#[derive(Debug, Default)]
pub struct MacPlatform {
    clipboard: MacClipboard,
    workspace: MacWorkspace,
    injector: MacPasteInjector,
    display: MacDisplayGeometry,
}

impl MacPlatform {
    /// Creates a native macOS platform bound to the system general pasteboard.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl ClipboardBackend for MacPlatform {
    fn change_count(&self) -> Result<i64, PlatformError> {
        self.clipboard.change_count()
    }

    fn read_snapshot(&self) -> Result<ClipboardSnapshot, PlatformError> {
        self.clipboard.read_snapshot()
    }

    fn write_representations(
        &self,
        reps: &[ClipboardRepresentation],
        mark_internal: bool,
    ) -> Result<i64, PlatformError> {
        self.clipboard.write_representations(reps, mark_internal)
    }

    fn write_items(
        &self,
        items: &[Vec<ClipboardRepresentation>],
        mark_internal: bool,
    ) -> Result<i64, PlatformError> {
        self.clipboard.write_items(items, mark_internal)
    }
}

impl ActiveAppBackend for MacPlatform {
    fn frontmost_app(&self) -> Option<ActiveAppInfo> {
        self.workspace.frontmost_app()
    }

    fn frontmost_pid(&self) -> Option<i32> {
        self.workspace.frontmost_pid()
    }

    fn activate_pid(&self, pid: i32) -> Result<(), PlatformError> {
        self.workspace.activate_pid(pid)
    }

    fn frontmost_context(&self, pid: i32) -> WindowContext {
        self.workspace.frontmost_context(pid)
    }

    fn focused_caret_bounds(&self, pid: i32) -> Option<CaretBounds> {
        self.workspace.focused_caret_bounds(pid)
    }
}

impl PasteInjectorBackend for MacPlatform {
    fn has_accessibility_permission(&self) -> bool {
        self.injector.has_accessibility_permission()
    }

    fn send_paste_shortcut(&self) -> Result<PasteOutcome, PlatformError> {
        self.injector.send_paste_shortcut()
    }
}

impl DisplayGeometryBackend for MacPlatform {
    fn active_shelf_bounds(&self, shelf_height: f32) -> ShelfBounds {
        self.display.active_shelf_bounds(shelf_height)
    }

    fn active_work_area(&self) -> ShelfBounds {
        self.display.active_work_area()
    }
}

impl FilePreviewBackend for MacPlatform {
    fn inspect_file(&self, path: &Path) -> FileQuickInfo {
        self.workspace.inspect_file(path)
    }
}
