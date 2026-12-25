//! Which keys really go down and come up while Shelf has the keyboard.
//!
//! GNOME runs a command for a shortcut and tells nobody when its key comes up. A window hears no
//! more: it is told nothing of a key that was pressed elsewhere, and on X11 such a key even repeats
//! as if it had been pressed here. The X11 server's raw events are the key moves themselves. Under
//! Wayland the server hears of keys only while one of its own windows has the keyboard.

use rustix::time::{ClockId, clock_gettime};

use crate::linux::x11;
use crate::{KeyMove, KeyWatchBackend};

/// The left and right Ctrl, Shift, Alt and Super, and Caps Lock, as X11 numbers them on Linux.
const MODIFIERS: [u32; 9] = [37, 105, 50, 62, 64, 108, 133, 134, 66];

#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxKeyWatch;

impl KeyWatchBackend for LinuxKeyWatch {
    fn watch_keys(&self, on: bool) -> bool {
        // As a Wayland window Shelf's keys do not pass through the X11 server.
        std::env::var_os("WAYLAND_DISPLAY").is_none_or(|v| v.is_empty())
            && x11::with(|server| server.watch_keys(on)).is_some()
    }

    fn take_key_moves(&self) -> Vec<KeyMove> {
        let moves = x11::with(|server| Some(server.key_moves())).unwrap_or_default();
        // The server stamps them with a clock that stops while the machine sleeps, and drops the
        // upper half.
        let (now, server_now) = (ms_since_boot(), ms(ClockId::Monotonic));
        let server_now = u32::try_from(server_now & u64::from(u32::MAX)).unwrap_or_default();
        moves
            .into_iter()
            .map(|(time, key, down)| KeyMove {
                at_ms: now.saturating_sub(u64::from(server_now.wrapping_sub(time))),
                keycode: key,
                down,
                is_modifier: MODIFIERS.contains(&key),
            })
            .collect()
    }

    fn is_any_keycode_down(&self, keycodes: &[u32]) -> Option<bool> {
        if !std::env::var_os("WAYLAND_DISPLAY").is_none_or(|v| v.is_empty()) {
            return None;
        }
        x11::with(|server| server.is_any_keycode_down(keycodes))
    }
}

/// Milliseconds since the machine started, asleep or not. Nobody can set this clock.
pub(super) fn ms_since_boot() -> u64 {
    ms(ClockId::Boottime)
}

fn ms(clock: ClockId) -> u64 {
    let now = clock_gettime(clock);
    u64::try_from(now.tv_sec * 1_000 + now.tv_nsec / 1_000_000).unwrap_or_default()
}
