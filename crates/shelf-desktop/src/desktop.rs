//! The few things Shelf asks of the operating system from the main thread, behind one seam so
//! headless runs and tests use [`FakePlatform`] and never touch the real clipboard or keyboard.

use shelf_platform::{
    ActiveAppBackend, ClipboardBackend, ClipboardRepresentation, ClipboardSnapshot, FakePlatform,
    PasteInjectorBackend, PasteOutcome,
};

pub(crate) struct Desktop {
    clipboard: Box<dyn ClipboardBackend>,
    apps: Box<dyn ActiveAppBackend>,
    keys: Box<dyn PasteInjectorBackend>,
    /// Whether no answer about the front app means Shelf itself is in front. On Linux it means
    /// nobody can tell: Wayland does not say.
    pub(crate) knows_front_app: bool,
}

impl std::fmt::Debug for Desktop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Desktop").finish_non_exhaustive()
    }
}

impl Desktop {
    #[cfg(target_os = "macos")]
    pub(crate) fn native() -> Self {
        Self {
            clipboard: Box::new(shelf_platform::MacClipboard::general()),
            apps: Box::new(shelf_platform::MacWorkspace),
            keys: Box::new(shelf_platform::MacPasteInjector),
            knows_front_app: true,
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn native() -> Self {
        Self {
            clipboard: Box::new(shelf_platform::LinuxClipboard::new()),
            apps: Box::new(shelf_platform::LinuxWorkspace),
            keys: Box::new(shelf_platform::LinuxPasteInjector),
            knows_front_app: false,
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub(crate) fn native() -> Self {
        Self::fake(&FakePlatform::new())
    }

    pub(crate) fn fake(platform: &FakePlatform) -> Self {
        Self {
            clipboard: Box::new(platform.clone()),
            apps: Box::new(platform.clone()),
            keys: Box::new(platform.clone()),
            knows_front_app: true,
        }
    }

    /// Reads what was just copied. The one capture call site on the main thread.
    pub(crate) fn read_clipboard(&self) -> Option<ClipboardSnapshot> {
        self.clipboard.read_snapshot().ok()
    }

    /// Replaces the clipboard, keeping each pasteboard item separate.
    pub(crate) fn write_items(&self, items: &[Vec<ClipboardRepresentation>]) -> bool {
        self.clipboard.write_items(items, true).is_ok()
    }

    /// The app in front, unless that is Shelf itself.
    pub(crate) fn front_pid(&self) -> Option<i32> {
        let me = i32::try_from(std::process::id()).unwrap_or(-1);
        self.apps
            .frontmost_pid()
            .filter(|pid| *pid > 0 && *pid != me)
    }

    pub(crate) fn activate(&self, pid: i32) {
        drop(self.apps.activate_pid(pid));
    }

    /// Whether the system lets Shelf press the paste keys.
    pub(crate) fn may_press_keys(&self) -> bool {
        self.keys.has_accessibility_permission()
    }

    /// Presses them. On Linux, not being allowed to raises the system's own notification.
    pub(crate) fn press_paste(&self) -> Option<PasteOutcome> {
        self.keys.send_paste_shortcut().ok()
    }
}
