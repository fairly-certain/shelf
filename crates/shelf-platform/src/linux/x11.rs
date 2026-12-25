//! The few things Shelf asks an X11 server: which window is active, whose it is, where the main
//! monitor is, and to show Shelf's own window where it belongs. One connection, no helper processes.

use std::sync::{Mutex, PoisonError};

use rune_x11::randr::MonitorInfo;
use rune_x11::xinput::{self, XIEventMask};
use rune_x11::xproto::{
    AtomEnum, ClientMessageEvent, CreateWindowAux, EventMask, GetPropertyReply, PropMode,
    WindowClass,
};
use rune_x11::{Event, XcbConn};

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

    /// The atom called `name`, made if there is none yet.
    pub(super) fn intern(&self, name: &[u8]) -> Option<u32> {
        let reply = self.conn.intern_atom(false, name).ok()?.reply();
        reply.ok().map(|reply| reply.atom)
    }

    /// What `atoms` are called, asked for all at once.
    pub(super) fn names(&self, atoms: &[u32]) -> Vec<String> {
        let asked: Vec<_> = atoms
            .iter()
            .filter_map(|&atom| self.conn.get_atom_name(atom).ok())
            .collect();
        asked
            .into_iter()
            .filter_map(|asked| asked.reply().ok())
            .map(|reply| String::from_utf8_lossy(&reply.name).into_owned())
            .collect()
    }

    /// An invisible window, for receiving events and answers.
    pub(super) fn create_window(&self, events: EventMask) -> Option<u32> {
        let window = self.conn.generate_id().ok()?;
        let options = CreateWindowAux::new().event_mask(events);
        let (root, kind) = (self.root, WindowClass::INPUT_ONLY);
        self.conn
            .create_window(0, window, root, 0, 0, 1, 1, 0, kind, 0, &options)
            .ok()?
            .ignore_error();
        Some(window)
    }

    /// All of a property, taken away from `window` if `take`. `None` when it has no such property.
    pub(super) fn property(
        &self,
        take: bool,
        window: u32,
        property: u32,
    ) -> Option<GetPropertyReply> {
        self.conn
            .get_property(take, window, property, AtomEnum::ANY, 0, u32::MAX / 4)
            .ok()?
            .reply()
            .ok()
            .filter(|reply| reply.type_ != rune_x11::NONE)
    }

    /// Whether `window` belongs to the window manager, which on GNOME is Mutter.
    pub(super) fn is_window_manager(&self, window: u32) -> bool {
        // One client's windows share every bit outside this mask.
        let mask = self.conn.setup().resource_id_mask;
        self.numbers(self.root, "_NET_SUPPORTING_WM_CHECK")
            .first()
            .is_some_and(|&manager| manager | mask == window | mask)
    }

    fn numbers(&self, window: u32, property: &str) -> Vec<u32> {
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

    /// See [`crate::linux::dock`].
    pub(crate) fn dock(&self, place: [i32; 4]) -> Option<()> {
        // Of WM_SIZE_HINTS, in words: which others count, x and y, the size, then the smallest and
        // the largest size.
        const POSITION_BY_PERSON: u32 = 1;
        let me = i32::try_from(std::process::id()).ok()?;
        let windows = self.conn.query_tree(self.root).ok()?.reply().ok()?.children;
        let (window, mut hints) = windows.into_iter().find_map(|window| {
            // Only a window meant to be seen has these.
            let hints = self.numbers(window, "WM_NORMAL_HINTS");
            (hints.len() >= 9 && self.pid(window) == Some(me)).then_some((window, hints))
        })?;
        let [x, y, width, height] = place.map(i32::cast_unsigned);
        hints[0] |= POSITION_BY_PERSON;
        hints[1..9].copy_from_slice(&[x, y, width, height, width, height, width, height]);
        let (kind, utility) = (
            self.atom("_NET_WM_WINDOW_TYPE")?,
            self.atom("_NET_WM_WINDOW_TYPE_UTILITY")?,
        );
        let replace = PropMode::REPLACE;
        self.conn
            .change_property32(
                replace,
                window,
                AtomEnum::WM_NORMAL_HINTS,
                AtomEnum::WM_SIZE_HINTS,
                &hints,
            )
            .ok()?;
        self.conn
            .change_property32(replace, window, kind, AtomEnum::ATOM, &[utility])
            .ok()?;
        // Rune shows the window over a connection of its own, and must not get there first.
        self.conn.sync().ok()
    }

    /// Starts or stops collecting what [`Self::key_moves`] gives.
    pub(crate) fn watch_keys(&self, on: bool) -> Option<()> {
        self.conn.xinput_xi_query_version(2, 1).ok()?.reply().ok()?;
        let mask = if on {
            XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_KEY_RELEASE
        } else {
            XIEventMask::default()
        };
        let events = xinput::EventMask {
            deviceid: xinput::Device::ALL_MASTER.into(),
            mask: vec![mask],
        };
        self.conn
            .xinput_xi_select_events(self.root, &[events])
            .ok()?
            .check()
            .ok()?;
        self.key_moves();
        Some(())
    }

    /// Every key that went down or came up since the last call: when, which, and whether down.
    ///
    /// Strips X11 synthetic auto-repeat release+press pairs (same keycode and same server time).
    pub(crate) fn key_moves(&self) -> Vec<(u32, u32, bool)> {
        // With its answer comes everything the server has said up to now.
        self.conn.sync().ok();
        let raw = std::iter::from_fn(|| self.conn.poll_for_event().ok()?)
            .filter_map(|event| match event {
                Event::XinputRawKeyPress(key) => Some((key.time, key.detail, true)),
                Event::XinputRawKeyRelease(key) => Some((key.time, key.detail, false)),
                _ => None,
            })
            .collect();
        filter_autorepeat_pairs(raw)
    }

    /// Whether any of `keycodes` is currently physically pressed according to the X11 server.
    ///
    /// Returns `None` while pinned `rune-x11` (rev `7455332`) does not expose X11 `QueryKeymap`
    /// (opcode 44) and `shelf-platform` denies `unsafe_code`. Once `rune-x11` adds
    /// `query_keymap`, plug the 32-byte reply into [`keymap_has_any_down`].
    pub(crate) fn is_any_keycode_down(&self, keycodes: &[u32]) -> Option<bool> {
        let _ = keycodes;
        None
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

/// Strips synthetic X11 auto-repeat pairs: any `RawKeyRelease` followed later in the same batch
/// at the exact same X11 server timestamp by a `RawKeyPress` for the same keycode (even when a
/// modifier event interleaves at that timestamp).
pub(super) fn filter_autorepeat_pairs(raw: Vec<(u32, u32, bool)>) -> Vec<(u32, u32, bool)> {
    let mut drop_idx = vec![false; raw.len()];
    for i in 0..raw.len() {
        if drop_idx[i] {
            continue;
        }
        let (t0, k0, d0) = raw[i];
        if d0 {
            continue;
        }
        for j in (i + 1)..raw.len() {
            if drop_idx[j] {
                continue;
            }
            let (t1, k1, d1) = raw[j];
            if t1 == t0 && d1 && k1 == k0 {
                drop_idx[i] = true;
                drop_idx[j] = true;
                break;
            }
        }
    }
    raw.into_iter()
        .enumerate()
        .filter_map(|(i, ev)| (!drop_idx[i]).then_some(ev))
        .collect()
}

/// Tests whether any keycode in `keycodes` has its bit set in a 32-byte X11 `QueryKeymap` reply.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "ready for XcbConn::query_keymap once pinned rune-x11 exposes opcode 44"
    )
)]
pub(super) fn keymap_has_any_down(keymap: &[u8; 32], keycodes: &[u32]) -> bool {
    keycodes.iter().any(|&code| {
        if code >= 256 {
            return false;
        }
        let byte = (code / 8) as usize;
        let bit = code % 8;
        (keymap[byte] & (1u8 << bit)) != 0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_synthetic_x11_autorepeat_release_press_pairs() {
        let raw = vec![
            (100, 56, true),
            // Synthetic repeat pair for keycode 56 at timestamp 600.
            (600, 56, false),
            (600, 56, true),
            // Real release followed by later press at a different timestamp.
            (650, 56, false),
            (720, 56, true),
            // Release of key 56 and immediate press of key 38 at the same time: keep both.
            (800, 56, false),
            (800, 38, true),
        ];
        assert_eq!(
            filter_autorepeat_pairs(raw),
            vec![
                (100, 56, true),
                (650, 56, false),
                (720, 56, true),
                (800, 56, false),
                (800, 38, true),
            ]
        );
    }

    #[test]
    fn filters_autorepeat_pair_with_interleaved_modifier_at_same_timestamp() {
        let raw = vec![
            (100, 56, true),
            // Synthetic repeat pair for keycode 56 at timestamp 900 with modifier 37 interleaved.
            (900, 56, false),
            (900, 37, true),
            (900, 56, true),
            // Different timestamp must not be paired.
            (950, 56, false),
            (951, 56, true),
        ];
        assert_eq!(
            filter_autorepeat_pairs(raw),
            vec![
                (100, 56, true),
                (900, 37, true),
                (950, 56, false),
                (951, 56, true),
            ]
        );
    }

    #[test]
    fn keymap_bitmask_checks_exact_keycode_bit() {
        let mut keymap = [0u8; 32];
        // X11 keycode 56 = byte 7, bit 0.
        keymap[7] = 1 << 0;
        assert!(keymap_has_any_down(&keymap, &[56]));
        assert!(keymap_has_any_down(&keymap, &[38, 56]));
        assert!(!keymap_has_any_down(&keymap, &[55, 57, 256]));
    }
}
