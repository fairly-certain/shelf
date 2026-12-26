//! The few things Shelf asks of the operating system from the main thread, behind one seam so
//! headless runs and tests use [`FakePlatform`] and never touch the real clipboard or keyboard.

use std::cell::RefCell;
use std::collections::VecDeque;

use shelf_platform::{
    ActiveAppBackend, CaretBounds, ClipboardBackend, ClipboardRepresentation, FakePlatform,
    KeyMove, KeyWatchBackend, PasteInjectorBackend, PasteOutcome,
};

const APP_CACHE_CAP: usize = 16;

pub(crate) struct Desktop {
    clipboard: Box<dyn ClipboardBackend>,
    apps: Box<dyn ActiveAppBackend>,
    keys: Box<dyn PasteInjectorBackend>,
    /// Only where a shortcut is a command that the desktop runs.
    key_watch: Option<Box<dyn KeyWatchBackend>>,
    /// Bounded LRU cache of `(pid, bundle_id, name)` so repeated opens skip icon/app lookups.
    app_cache: RefCell<VecDeque<(i32, Option<String>, String)>>,
    /// Whether `app_identity_for_pid` may call the native icon-free workspace lookup.
    native_identity: bool,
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
            app_cache: RefCell::new(VecDeque::new()),
            native_identity: true,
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
            app_cache: RefCell::new(VecDeque::new()),
            native_identity: true,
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
            app_cache: RefCell::new(VecDeque::new()),
            native_identity: false,
            knows_front_app: true,
        }
    }

    /// As on Linux, where Shelf can see the keys of its shortcut.
    #[cfg(test)]
    pub(crate) fn with_key_watch(mut self, platform: &FakePlatform) -> Self {
        self.key_watch = Some(Box::new(platform.clone()));
        self
    }

    /// Replaces the clipboard backend for tests (for example, to simulate a write failure).
    #[cfg(test)]
    pub(crate) fn with_clipboard(mut self, clipboard: Box<dyn ClipboardBackend>) -> Self {
        self.clipboard = clipboard;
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

    /// Whether any of `keycodes` is currently physically held down, if the platform can tell.
    pub(crate) fn is_any_keycode_down(&self, keycodes: &[u32]) -> Option<bool> {
        self.key_watch
            .as_ref()
            .and_then(|keys| keys.is_any_keycode_down(keycodes))
    }

    /// Asks for the keyboard as a taskbar would for a person who clicked Shelf in it.
    pub(crate) fn ask_for_keyboard(&self) {
        self.activate(i32::try_from(std::process::id()).unwrap_or(-1));
    }

    /// Replaces the clipboard, keeping each pasteboard item separate.
    pub(crate) fn write_items(&self, items: &[Vec<ClipboardRepresentation>]) -> bool {
        self.clipboard.write_items(items, true).is_ok()
    }

    /// Writes a secret plain-text string (such as a one-time phone pairing link) on the main
    /// thread, marked concealed and internal so Shelf and third-party managers skip recording it.
    pub(crate) fn write_concealed_plain_text(&self, text: &str) -> Result<(), String> {
        self.clipboard
            .write_concealed_plain_text(text)
            .map(|_| ())
            .map_err(|err| err.to_string())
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

    /// Cached `(bundle_id, name)` for `pid`, using the icon-free native lookup on cache miss.
    pub(crate) fn app_identity_for_pid(&self, pid: i32) -> Option<(Option<String>, String)> {
        {
            let mut cache = self.app_cache.borrow_mut();
            if let Some(pos) = cache
                .iter()
                .position(|(cached_pid, _, _)| *cached_pid == pid)
                && let Some(entry) = cache.remove(pos)
            {
                let result = (entry.1.clone(), entry.2.clone());
                cache.push_front(entry);
                return Some(result);
            }
        }
        let (bundle, name) = if self.native_identity {
            #[cfg(target_os = "macos")]
            {
                shelf_platform::MacWorkspace::app_identity_for_pid(pid)?
            }
            #[cfg(target_os = "linux")]
            {
                shelf_platform::LinuxWorkspace::app_identity_for_pid(pid)?
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                let app = self.apps.frontmost_app().filter(|a| a.pid == pid)?;
                let bundle = (!app.bundle_id.is_empty()).then_some(app.bundle_id);
                (bundle, app.name)
            }
        } else {
            let app = self.apps.frontmost_app().filter(|a| a.pid == pid)?;
            let bundle = (!app.bundle_id.is_empty()).then_some(app.bundle_id);
            (bundle, app.name)
        };
        let mut cache = self.app_cache.borrow_mut();
        cache.truncate(APP_CACHE_CAP - 1);
        cache.push_front((pid, bundle.clone(), name.clone()));
        Some((bundle, name))
    }

    /// Name of the frontmost non-Shelf app, cached by PID so repeated opens avoid icon decoding.
    #[allow(dead_code)]
    pub(crate) fn front_app_name(&self) -> Option<String> {
        let pid = self.front_pid()?;
        self.app_identity_for_pid(pid).map(|(_, name)| name)
    }

    /// Screen-space bounds of the focused text caret (or fallback element/window) in `pid`.
    pub(crate) fn focused_caret_bounds(&self, pid: i32) -> Option<CaretBounds> {
        self.apps.focused_caret_bounds(pid)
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
