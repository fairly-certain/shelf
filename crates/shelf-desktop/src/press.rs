//! One press of a key is one toggle, however long the key is held.
//!
//! A desktop shortcut that runs `shelf toggle` says neither when its key goes down nor when it
//! comes up. Holding it runs the command again and again. Two things tell a held key from a second
//! press: when each command ran, and whether the shortcut's modifier keys came up in between, which
//! Shelf sees while it has the keyboard.
//!
//! Where Shelf registers a shortcut itself, Rune passes on one press for both.

/// No second press comes this soon. A keyboard's own first repeat comes after 250 ms on Linux, and
/// a remapper such as Toshy presses its shortcut again at it, so to GNOME that is a new press.
const SOONEST_SECOND_PRESS_MS: u64 = 340;
/// How far from the desktop's repeat delay its first repeat may be seen.
const EARLY_MS: u64 = 25;
const LATE_MS: u64 = 60;

/// Tells a held key from a pressed one among `shelf toggle` commands.
#[derive(Debug)]
pub(crate) struct Commands {
    /// How long a key is held before it repeats, and how often it does then.
    pub(crate) repeat_ms: (u64, u64),
    /// When the last command ran, whether or not it counted.
    last_ms: u64,
    /// A modifier key is down.
    held: bool,
    /// Every modifier key has been seen to come up since the last command.
    let_go: bool,
}

impl Default for Commands {
    fn default() -> Self {
        Self {
            // GNOME's own defaults, until the settings have been read.
            repeat_ms: (500, 30),
            last_ms: 0,
            held: false,
            let_go: false,
        }
    }
}

impl Commands {
    /// Takes in a command. False when it is the key of the last one, still held.
    pub(crate) fn is_new_press(&mut self, at_ms: u64) -> bool {
        let gap = at_ms.saturating_sub(self.last_ms);
        let (delay, interval) = self.repeat_ms;
        let repeats_on = gap < SOONEST_SECOND_PRESS_MS.max(interval + LATE_MS);
        let first_repeat =
            !self.let_go && (delay.saturating_sub(EARLY_MS)..=delay + LATE_MS).contains(&gap);
        self.last_ms = at_ms;
        self.let_go = false;
        !(repeats_on || first_repeat)
    }

    /// Whether the shortcut of the last command is known to be down.
    pub(crate) const fn is_held(&self) -> bool {
        self.held
    }

    /// Whether any modifier key is down now, seen while Shelf has the keyboard.
    pub(crate) const fn see(&mut self, held: bool) {
        self.let_go |= self.held && !held;
        self.held = held;
    }

    /// Shelf is about to give the keyboard up, so it no longer sees the keys.
    pub(crate) const fn lose_sight(&mut self) {
        self.held = false;
    }

    /// Another window took the keyboard. Rune reports every key up just before that, held or not.
    pub(crate) const fn keyboard_taken(&mut self) {
        self.let_go = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Which of the commands at these times count, with the modifiers seen up after some.
    fn count(times: &[u64], let_go_after: &[u64]) -> Vec<u64> {
        let mut commands = Commands::default();
        let mut counted = Vec::new();
        for at in times {
            if commands.is_new_press(100_000 + at) {
                counted.push(*at);
            }
            if let_go_after.contains(at) {
                commands.see(true);
                commands.see(false);
            }
        }
        counted
    }

    #[test]
    fn a_held_key_counts_once_and_a_second_tap_counts() {
        // As recorded on GNOME, give or take a busy machine: the first repeat, then every 30 ms.
        let held: Vec<u64> = std::iter::once(0).chain((497..3_000).step_by(31)).collect();
        assert_eq!(count(&held, &[]), [0]);
        assert_eq!(count(&[0, 545, 560, 610], &[]), [0]);
        assert_eq!(count(&[0, 500], &[]), [0], "let go after a single repeat");
        assert_eq!(count(&[0, 500, 900], &[]), [0, 900]);
        // Toshy taps its shortcut, presses it for good at 250 ms, and GNOME repeats that.
        let toshy: Vec<u64> = [0, 250]
            .into_iter()
            .chain((750..3_000).step_by(30))
            .collect();
        assert_eq!(count(&toshy, &[0]), [0]);

        assert_eq!(count(&[0, 400, 800], &[]), [0, 400, 800]);
        assert_eq!(count(&[0, 800, 1_600], &[]), [0, 800, 1_600]);
        // Just as a held key would repeat, but the modifiers came up in between.
        assert_eq!(count(&[0, 500, 1_000], &[0, 500]), [0, 500, 1_000]);
    }

    #[test]
    fn a_slow_keyboard_setting_is_followed() {
        let mut commands = Commands {
            repeat_ms: (1_000, 400),
            ..Commands::default()
        };
        let at = [0, 1_000, 1_400, 1_800, 2_700].map(|ms| 100_000 + ms);
        let counted = at.map(|ms| commands.is_new_press(ms));
        assert_eq!(counted, [true, false, false, false, true]);
    }
}
