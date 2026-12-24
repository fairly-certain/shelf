//! Portable OS boundary traits for Shelf (clipboard observation, write-back, frontmost app,
//! paste injection, display geometry, and file previews), plus a deterministic in-memory fake
//! backend and target-gated native OS adapters (`macos`, future `linux`).

pub mod fake;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod traits;

use thiserror::Error;

pub use fake::FakePlatform;
#[cfg(target_os = "linux")]
pub use linux::{
    LinuxClipboard, LinuxDisplayGeometry, LinuxPasteInjector, LinuxPlatform, LinuxWorkspace,
};
#[cfg(target_os = "macos")]
pub use macos::{MacClipboard, MacDisplayGeometry, MacPasteInjector, MacPlatform, MacWorkspace};
pub use traits::{
    ActiveAppBackend, ActiveAppInfo, ClipboardBackend, ClipboardRepresentation, ClipboardSnapshot,
    DisplayGeometryBackend, FilePreviewBackend, FileQuickInfo, MAX_REPRESENTATION_BYTES,
    PasteInjectorBackend, PasteOutcome, SHELF_INTERNAL_UTI, ShelfBounds,
};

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
