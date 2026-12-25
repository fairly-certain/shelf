//! One press of a key is one toggle, however long the key is held.
//!
//! A desktop shortcut that runs `shelf toggle` says neither when its key goes down nor when it
//! comes up. Holding it runs the command again and again. Two things tell a held key from a second
//! press: when each command ran, and whether a key moved in between, which Shelf sees while it has
//! the keyboard.
//!
//! Where Shelf registers a shortcut itself, Rune passes on one press for both.

use std::collections::HashSet;

use shelf_platform::KeyMove;

/// No second press comes this soon. A keyboard's own first repeat comes after 250 ms on Linux, and
/// a remapper such as Toshy presses its shortcut again at it, so to GNOME that is a new press.
const SOONEST_SECOND_PRESS_MS: u64 = 340;
/// How far from the desktop's repeat delay its first repeat may be seen.
const EARLY_MS: u64 = 25;
const LATE_MS: u64 = 60;
/// How long the desktop may take to run the command of a key. The key can be up again by then.
const RUN_WITHIN_MS: u64 = 250;

/// Tells a held key from a pressed one among `shelf toggle` commands.
///
/// All times are in milliseconds since the machine started, so setting the clock changes nothing.
#[derive(Debug)]
pub(crate) struct Commands {
    /// How long a key is held before it repeats, and how often it does then.
    pub(crate) repeat_ms: (u64, u64),
    /// When the newest command ran, whether or not it counted.
    last_ms: Option<u64>,
    /// Keys that moved since then. Empty where Shelf cannot see them.
    moves: Vec<KeyMove>,
    sees_keys: bool,
    /// When a key that is no modifier last came up.
    letter_up_ms: Option<u64>,
    /// One went down since Shelf began to watch.
    letter_pressed: bool,
    /// Non-modifier keycodes currently held down since Shelf began to watch.
    down_keycodes: HashSet<u32>,
    /// Non-modifier keycode(s) associated with the active shortcut hold, if observed.
    tracked_keycodes: Vec<u32>,
}

impl Default for Commands {
    fn default() -> Self {
        Self {
            // GNOME's own defaults, until the settings have been read.
            repeat_ms: (500, 30),
            last_ms: None,
            moves: Vec::new(),
            sees_keys: false,
            letter_up_ms: None,
            letter_pressed: false,
            down_keycodes: HashSet::new(),
            tracked_keycodes: Vec::new(),
        }
    }
}

impl Commands {
    /// Takes in a command. False when it is the key of the last one, still held.
    ///
    /// Commands of one key can arrive in any order. One that ran before the newest is no news.
    pub(crate) fn is_new_press(&mut self, at_ms: u64) -> bool {
        let Some(last_ms) = self.last_ms else {
            self.last_ms = Some(at_ms);
            return true;
        };
        if at_ms <= last_ms {
            return false;
        }
        let gap = at_ms - last_ms;
        let (delay, interval) = self.repeat_ms;
        let repeats_on = gap < SOONEST_SECOND_PRESS_MS.max(interval + LATE_MS);
        // A key that came up only now may have repeated just before.
        let moved = self.moves.iter().any(|key| {
            let known_ms = key.at_ms + if key.down { 0 } else { LATE_MS };
            key.at_ms > last_ms && known_ms <= at_ms
        });
        let first_repeat =
            !moved && (delay.saturating_sub(EARLY_MS)..=delay + LATE_MS).contains(&gap);
        self.last_ms = Some(at_ms);
        self.moves.retain(|key| key.at_ms > at_ms);
        !(repeats_on || first_repeat)
    }

    /// Shelf begins to watch the keys, or finds that it cannot.
    pub(crate) fn watch(&mut self, sees_keys: bool) {
        self.sees_keys = sees_keys;
        self.letter_pressed = false;
        self.letter_up_ms = None;
        self.down_keycodes.clear();
        self.tracked_keycodes.clear();
    }

    pub(crate) fn see(&mut self, moves: Vec<KeyMove>) {
        for key in moves {
            if key.is_modifier {
                self.moves.push(key);
                continue;
            }
            if key.down {
                // Ignore duplicate press events for a keycode already held down (e.g. X11 repeat).
                if !self.down_keycodes.insert(key.keycode) {
                    continue;
                }
                self.letter_pressed = true;
                if !self.tracked_keycodes.contains(&key.keycode) {
                    self.tracked_keycodes.push(key.keycode);
                }
                self.moves.push(key);
            } else {
                self.down_keycodes.remove(&key.keycode);
                if self.down_keycodes.is_empty() {
                    self.letter_up_ms = Some(key.at_ms);
                    self.tracked_keycodes.retain(|&code| code != key.keycode);
                }
                self.moves.push(key);
            }
        }
    }

    /// Tracked non-modifier shortcut keycode(s) currently observed as pressed.
    pub(crate) fn tracked_keycodes(&self) -> &[u32] {
        &self.tracked_keycodes
    }

    /// Whether the letter of the last command's shortcut has not been seen to come up.
    pub(crate) fn is_letter_down(&self) -> bool {
        self.sees_keys
            && self
                .letter_up_ms
                .is_none_or(|up| self.last_ms.is_some_and(|last| up + RUN_WITHIN_MS < last))
    }

    /// Whether a letter that arrives now was typed before Shelf was watching: it is the shortcut's
    /// own, still held and repeating.
    pub(crate) const fn is_letter_from_before(&self) -> bool {
        self.sees_keys && !self.letter_pressed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Which of the commands at these times count, with a key of the shortcut seen to come up at
    /// others.
    fn count(times: &[u64], ups: &[u64]) -> Vec<u64> {
        let mut commands = Commands::default();
        let mut counted = Vec::new();
        let mut last = 0;
        for &at in times {
            let seen = ups.iter().filter(|&&up| up >= last && up < at + 50);
            commands.see(
                seen.map(|up| KeyMove {
                    at_ms: 100_000 + up,
                    keycode: 56,
                    down: false,
                    is_modifier: false,
                })
                .collect(),
            );
            if commands.is_new_press(100_000 + at) {
                counted.push(at);
            }
            last = at + 50;
        }
        counted
    }

    fn held_from(from: u64, to: u64) -> Vec<u64> {
        std::iter::once(from)
            .chain((from + 500..to).step_by(30))
            .collect()
    }

    #[test]
    fn a_held_key_counts_once_and_a_second_tap_counts() {
        // As recorded on GNOME, give or take a busy machine: the first repeat, then every 30 ms.
        let held: Vec<u64> = std::iter::once(0).chain((497..3_000).step_by(31)).collect();
        assert_eq!(count(&held, &[]), [0]);
        assert_eq!(count(&[0, 545, 560, 610], &[]), [0]);
        assert_eq!(count(&[0, 500], &[]), [0], "let go after a single repeat");
        assert_eq!(count(&[0, 500, 900], &[]), [0, 900]);
        assert_eq!(
            count(&[0, 500], &[505]),
            [0],
            "let go before the repeat was heard of"
        );
        // Toshy taps its shortcut, presses it for good at 250 ms, and GNOME repeats that.
        let toshy: Vec<u64> = std::iter::once(0).chain(held_from(250, 3_000)).collect();
        assert_eq!(count(&toshy, &[60]), [0]);

        assert_eq!(count(&[0, 400, 800], &[]), [0, 400, 800]);
        assert_eq!(count(&[0, 800, 1_600], &[]), [0, 800, 1_600]);
        // Just as a held key would repeat, but a key came up in between.
        assert_eq!(count(&[0, 500, 1_000], &[80, 580]), [0, 500, 1_000]);
    }

    #[test]
    fn pressing_a_modifier_again_makes_it_a_second_press() {
        let mut commands = Commands::default();
        assert!(commands.is_new_press(1_000));
        // The first press was over before Shelf had the keyboard. The second begins with Ctrl.
        commands.see(vec![KeyMove {
            at_ms: 1_480,
            keycode: 37,
            down: true,
            is_modifier: true,
        }]);
        assert!(commands.is_new_press(1_500));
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

    /// On a busy machine the commands of one hold overtake each other. Going back in time once made
    /// the next one look like a second press.
    #[test]
    fn the_commands_of_one_hold_count_once_in_any_order_a_busy_machine_gives_them() {
        let held = held_from(0, 3_000);
        for late_by in 1..11 {
            let mut heard = held.clone();
            // Every third one is overtaken by up to ten others, 300 ms worth.
            for at in (0..heard.len()).step_by(3) {
                let to = (at + late_by).min(heard.len() - 1);
                heard[at..=to].rotate_left(1);
            }
            assert_ne!(heard, held);
            assert_eq!(count(&heard, &[]).len(), 1, "{heard:?}");
        }
    }

    #[test]
    fn duplicate_press_is_ignored_and_only_tracked_keycode_releases_letter() {
        let mut commands = Commands::default();
        commands.watch(true);
        // Shortcut key 'b' (X11 keycode 56) goes down at 1_000.
        commands.see(vec![KeyMove {
            at_ms: 1_000,
            keycode: 56,
            down: true,
            is_modifier: false,
        }]);
        assert!(commands.is_new_press(1_000));
        assert_eq!(commands.tracked_keycodes(), [56]);
        // Duplicate repeat press on already-down keycode 56 is ignored.
        commands.see(vec![KeyMove {
            at_ms: 1_480,
            keycode: 56,
            down: true,
            is_modifier: false,
        }]);
        assert!(
            !commands.is_new_press(1_500),
            "duplicate down on already-held keycode must not look like a new press"
        );
        assert!(commands.is_letter_down());

        // Releasing an unrelated key (e.g. 'a' = 38) must not release the held shortcut key 56.
        commands.see(vec![KeyMove {
            at_ms: 1_520,
            keycode: 38,
            down: false,
            is_modifier: false,
        }]);
        assert_eq!(commands.tracked_keycodes(), [56]);
        assert!(commands.is_letter_down());

        // Releasing the tracked shortcut key 56 clears it.
        commands.see(vec![KeyMove {
            at_ms: 1_540,
            keycode: 56,
            down: false,
            is_modifier: false,
        }]);
        assert!(commands.tracked_keycodes().is_empty());
        assert!(!commands.is_letter_down());
    }

    #[test]
    fn pre_held_shortcut_release_clears_letter_down_after_other_key_tap() {
        let mut commands = Commands::default();
        commands.watch(true);
        // Shortcut key 56 was already held before watch(true) started.
        assert!(commands.is_new_press(1_000));
        assert!(commands.is_letter_down());

        // User briefly taps and releases another key (38) while 56 stays held.
        commands.see(vec![
            KeyMove {
                at_ms: 1_050,
                keycode: 38,
                down: true,
                is_modifier: false,
            },
            KeyMove {
                at_ms: 1_080,
                keycode: 38,
                down: false,
                is_modifier: false,
            },
        ]);
        assert!(commands.tracked_keycodes().is_empty());

        // A later repeat arrives past the 250 ms RUN_WITHIN_MS window of key 38's release.
        assert!(commands.is_new_press(1_500));
        assert!(commands.is_letter_down());

        // Now the pre-held shortcut key 56 is released; it was never seen going down.
        commands.see(vec![KeyMove {
            at_ms: 1_520,
            keycode: 56,
            down: false,
            is_modifier: false,
        }]);
        assert!(commands.tracked_keycodes().is_empty());
        assert!(!commands.is_letter_down());
    }
}
