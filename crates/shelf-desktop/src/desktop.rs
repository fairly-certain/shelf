//! The few things Shelf asks of the operating system from the main thread, behind one seam so
//! headless runs and tests use [`FakePlatform`] and never touch the real clipboard or keyboard.

use shelf_platform::{
    ActiveAppBackend, ClipboardBackend, ClipboardRepresentation, FakePlatform, KeyMove,
    KeyWatchBackend, PasteInjectorBackend, PasteOutcome,
};

pub(crate) struct Desktop {
    clipboard: Box<dyn ClipboardBackend>,
    apps: Box<dyn ActiveAppBackend>,
    keys: Box<dyn PasteInjectorBackend>,
    /// Only where a shortcut is a command that the desktop runs.
    key_watch: Option<Box<dyn KeyWatchBackend>>,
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
    /// The real desktop, and a second handle to its clipboard for reading on another thread.
    #[cfg(target_os = "macos")]
    pub(crate) fn native() -> (Self, Box<dyn ClipboardBackend>) {
        let desktop = Self {
            clipboard: Box::new(shelf_platform::MacClipboard::general()),
            apps: Box::new(shelf_platform::MacWorkspace),
            keys: Box::new(shelf_platform::MacPasteInjector),
            key_watch: None,
            knows_front_app: true,
        };
        (desktop, Box::new(shelf_platform::MacClipboard::general()))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn native() -> (Self, Box<dyn ClipboardBackend>) {
        let clipboard = shelf_platform::LinuxClipboard::new();
        let desktop = Self {
            clipboard: Box::new(clipboard.clone()),
            apps: Box::new(shelf_platform::LinuxWorkspace),
            keys: Box::new(shelf_platform::LinuxPasteInjector),
            key_watch: Some(Box::new(shelf_platform::linux::LinuxKeyWatch)),
            knows_front_app: false,
        };
        (desktop, Box::new(clipboard))
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub(crate) fn native() -> (Self, Box<dyn ClipboardBackend>) {
        let platform = FakePlatform::new();
        (Self::fake(&platform), Box::new(platform))
    }

    pub(crate) fn fake(platform: &FakePlatform) -> Self {
        Self {
            clipboard: Box::new(platform.clone()),
            apps: Box::new(platform.clone()),
            keys: Box::new(platform.clone()),
            key_watch: None,
            knows_front_app: true,
        }
    }

    /// As on Linux, where Shelf can see the keys of its shortcut.
    #[cfg(test)]
    pub(crate) fn with_key_watch(mut self, platform: &FakePlatform) -> Self {
        self.key_watch = Some(Box::new(platform.clone()));
        self
    }

    /// Whether the desktop leaves it to Shelf to find out who has the keyboard and for how long.
    pub(crate) const fn is_linux(&self) -> bool {
        self.key_watch.is_some()
    }

    /// Starts or stops telling real key presses from repeats. Returns whether that can be told.
    pub(crate) fn watch_keys(&self, on: bool) -> bool {
        self.key_watch
            .as_ref()
            .is_some_and(|keys| keys.watch_keys(on))
    }

    /// Keys that went down or came up since the last call.
    pub(crate) fn key_moves(&self) -> Vec<KeyMove> {
        self.key_watch
            .as_ref()
            .map_or_else(Vec::new, |keys| keys.take_key_moves())
    }

    /// Asks for the keyboard as a taskbar would for a person who clicked Shelf in it.
    pub(crate) fn ask_for_keyboard(&self) {
        self.activate(i32::try_from(std::process::id()).unwrap_or(-1));
    }

    /// Replaces the clipboard, keeping each pasteboard item separate.
    pub(crate) fn write_items(&self, items: &[Vec<ClipboardRepresentation>]) -> bool {
        self.clipboard.write_items(items, true).is_ok()
    }

    /// Changes whenever anyone writes the clipboard. `None` when the system will not say.
    pub(crate) fn clipboard_version(&self) -> Option<i64> {
        self.clipboard.change_count().ok()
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

    /// Tells the person to press them, without a window of Shelf's own.
    pub(crate) fn ask_to_paste(&self) {
        self.keys.ask_to_paste();
    }
}
