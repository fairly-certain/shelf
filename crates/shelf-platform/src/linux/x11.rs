//! The few window-manager questions Shelf asks an X11 server: which window is active, whose it is,
//! and where the main monitor is. One connection, no helper processes.

use std::sync::{Mutex, PoisonError};

use rune_x11::XcbConn;
use rune_x11::randr::MonitorInfo;
use rune_x11::xproto::{AtomEnum, ClientMessageEvent, EventMask};

/// Longest property read, in 32-bit units. Enough for a few thousand windows.
const PROPERTY_LIMIT: u32 = 4096;

pub(crate) struct X11 {
    pub(super) conn: XcbConn,
    pub(super) root: u32,
}

/// The active window's owner, as the window itself reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveWindow {
    pub(crate) pid: i32,
    pub(crate) class: String,
}

static SERVER: Mutex<Option<X11>> = Mutex::new(None);

/// Runs `ask` on the shared connection, reopening it once if the server has gone away.
pub(crate) fn with<T>(ask: impl Fn(&X11) -> Option<T>) -> Option<T> {
    std::env::var_os("DISPLAY").filter(|display| !display.is_empty())?;
    let mut server = SERVER.lock().unwrap_or_else(PoisonError::into_inner);
    if server.as_ref().is_some_and(|x| x.conn.sync().is_err()) {
        *server = None;
    }
    if server.is_none() {
        *server = X11::connect();
    }
    ask(server.as_ref()?)
}

impl X11 {
    pub(super) fn connect() -> Option<Self> {
        let (conn, screen) = XcbConn::connect(None).ok()?;
        let root = conn.setup().roots.get(screen)?.root;
        Some(Self { conn, root })
    }

    fn atom(&self, name: &str) -> Option<u32> {
        let atom = self
            .conn
            .intern_atom(true, name.as_bytes())
            .ok()?
            .reply()
            .ok()?
            .atom;
        (atom != rune_x11::NONE).then_some(atom)
    }

    pub(super) fn numbers(&self, window: u32, property: &str) -> Vec<u32> {
        self.atom(property)
            .and_then(|atom| {
                let reply = self
                    .conn
                    .get_property(false, window, atom, AtomEnum::ANY, 0, PROPERTY_LIMIT)
                    .ok()?
                    .reply()
                    .ok()?;
                Some(reply.value32()?.collect())
            })
            .unwrap_or_default()
    }

    fn pid(&self, window: u32) -> Option<i32> {
        let pid = i32::try_from(*self.numbers(window, "_NET_WM_PID").first()?).ok()?;
        (pid > 0).then_some(pid)
    }

    /// The process that owns the active window. `None` when no X11 window is active. With a
    /// Wayland app in front, Mutter names a window of its own here, which has no process ID.
    pub(crate) fn active_pid(&self) -> Option<i32> {
        self.pid(self.active_window()?)
    }

    pub(crate) fn active(&self) -> Option<ActiveWindow> {
        let window = self.active_window()?;
        let pid = self.pid(window)?;
        let class = self
            .conn
            .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::ANY, 0, 256)
            .ok()?
            .reply()
            .ok()?
            .value;
        // Two NUL-terminated names: the instance, then the class.
        let class = class
            .split(|&b| b == 0)
            .filter(|part| !part.is_empty())
            .nth(1)?;
        Some(ActiveWindow {
            pid,
            class: String::from_utf8_lossy(class).into_owned(),
        })
    }

    fn active_window(&self) -> Option<u32> {
        let window = *self.numbers(self.root, "_NET_ACTIVE_WINDOW").first()?;
        (window != rune_x11::NONE).then_some(window)
    }

    /// Asks the window manager to bring the newest window of `pid` forward.
    pub(crate) fn activate(&self, pid: i32) -> Option<()> {
        let window = self
            .numbers(self.root, "_NET_CLIENT_LIST_STACKING")
            .into_iter()
            .rev()
            .find(|&window| self.pid(window) == Some(pid))?;
        // Source 2: a request made for the user, which window managers do not hold back.
        let data = [2, rune_x11::CURRENT_TIME, 0, 0, 0];
        let event = ClientMessageEvent::new(32, window, self.atom("_NET_ACTIVE_WINDOW")?, data);
        let to_manager = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        self.conn
            .send_event(false, self.root, to_manager, event)
            .ok()?;
        self.conn.flush().ok()
    }

    /// The primary monitor, or the first when none is marked.
    pub(crate) fn main_monitor(&self) -> Option<MonitorInfo> {
        let monitors = self
            .conn
            .randr_get_monitors(self.root, true)
            .ok()?
            .reply()
            .ok()?
            .monitors;
        let primary = monitors.iter().position(|m| m.primary).unwrap_or(0);
        monitors.into_iter().nth(primary)
    }
}
