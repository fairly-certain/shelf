//! Native Linux platform adapters (`wl-clipboard` / `xclip`, Wayland/X11 workspace inspection,
//! `wtype` / `xdotool` / `ydotool` paste injection, and `xrandr` display geometry).

pub mod clipboard;
pub mod display;
pub mod inject;
pub mod mime;
pub(crate) mod process;
pub mod workspace;

pub use clipboard::LinuxClipboard;
pub use display::LinuxDisplayGeometry;
pub use inject::LinuxPasteInjector;
pub use workspace::LinuxWorkspace;

/// Convenience bundle combining all Linux native platform adapters.
#[derive(Debug, Clone)]
pub struct LinuxPlatform {
    pub clipboard: LinuxClipboard,
    pub workspace: LinuxWorkspace,
    pub injector: LinuxPasteInjector,
    pub display: LinuxDisplayGeometry,
}

impl Default for LinuxPlatform {
    fn default() -> Self {
        Self {
            clipboard: LinuxClipboard::new(),
            workspace: LinuxWorkspace,
            injector: LinuxPasteInjector,
            display: LinuxDisplayGeometry,
        }
    }
}
