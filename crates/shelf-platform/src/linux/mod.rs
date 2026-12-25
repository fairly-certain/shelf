//! Native Linux adapters: the clipboard through Rune, windows and monitors through X11 or
//! Hyprland's socket, and paste injection through an installed tool.

pub mod app;
pub mod clipboard;
pub mod display;
mod holder;
pub mod inject;
mod keys;
mod marks;
mod mime;
mod portal;
mod process;
mod session;
pub mod workspace;
mod x11;

pub use clipboard::LinuxClipboard;
pub use display::{LinuxDisplayGeometry, dock};
pub use inject::LinuxPasteInjector;
pub use keys::LinuxKeyWatch;
pub use session::{begin, is_gnome};
pub use workspace::LinuxWorkspace;

/// Convenience bundle combining all Linux native platform adapters.
#[derive(Debug, Clone, Default)]
pub struct LinuxPlatform {
    pub clipboard: LinuxClipboard,
    pub workspace: LinuxWorkspace,
    pub injector: LinuxPasteInjector,
    pub display: LinuxDisplayGeometry,
}
