//! Portable OS boundary traits for Shelf (clipboard observation, write-back, frontmost app,
//! paste injection, display geometry, and file previews), plus a deterministic in-memory fake
//! backend and target-gated native OS adapters (`macos`, future `linux`).

pub mod fake;
mod git;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod memory;
pub mod traits;

use thiserror::Error;

pub use fake::FakePlatform;
pub use git::resolve_git_context;
#[cfg(target_os = "linux")]
pub use linux::{
    LinuxClipboard, LinuxDisplayGeometry, LinuxPasteInjector, LinuxPlatform, LinuxWorkspace,
};
#[cfg(target_os = "macos")]
pub use macos::{MacClipboard, MacDisplayGeometry, MacPasteInjector, MacPlatform, MacWorkspace};
pub use traits::{
    ActiveAppBackend, ActiveAppInfo, CONCEALED_UTIS, CaretBounds, CaretSource, ClipboardBackend,
    ClipboardRepresentation, ClipboardSnapshot, DisplayGeometryBackend, FilePreviewBackend,
    FileQuickInfo, KeyMove, KeyWatchBackend, MAX_REPRESENTATION_BYTES, MissingReason,
    MissingRepresentation, PasteInjectorBackend, PasteOutcome, SHELF_INTERNAL_UTI, SOURCE_URL_UTI,
    ShelfBounds, WindowContext, is_concealed_uti,
};

/// Turns this process into the clipboard helper and exits, if it was started as one.
///
/// On macOS, reading the clipboard starts a second copy of the running executable for a moment, so
/// that a stuck source app blocks that process and not Shelf. Every program that reads the
/// clipboard must call this first in `main`, before parsing arguments. Elsewhere it does nothing.
pub fn run_helper_if_requested() {
    #[cfg(target_os = "macos")]
    macos::helper::run_if_requested();
}

/// Errors produced by OS clipboard, focus, display, or Accessibility bridges.
#[derive(Debug, Error)]
pub enum PlatformError {
    /// Required OS service or pasteboard is unavailable.
    #[error("platform service unavailable: {0}")]
    Unavailable(String),
    /// Required OS permission (e.g. Accessibility) is missing.
    #[error("platform permission denied: {0}")]
    PermissionDenied(String),
    /// Clipboard or file representation payload was malformed.
    #[error("invalid platform data: {0}")]
    InvalidData(String),
    /// Underlying filesystem error.
    #[error("platform I/O error: {0}")]
    Io(#[from] std::io::Error),
}
