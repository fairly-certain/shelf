//! Random orders of keys, searches, arrivals and deletions against the real app, worker and store.
//! Whatever the order, only a clip that a key was pressed for may be pasted, copied, starred or
//! deleted, and a key that did nothing has to be explained.

use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::model::FilterTab;

/// More than a page, so End has to load the rest first.
const CLIPS: usize = 70;
const ROUNDS: usize = 40;

/// The same numbers every time for the same seed.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from((self.0 >> 11) % sides as u64).unwrap()
    }

    fn pick<T: Clone>(&mut self, from: &[T]) -> T {
        from[self.roll(from.len())].clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Do {
    /// Puts it on the clipboard.
    Use,
    Star,
    Delete,
}

/// Which clip a key was about, going by what was on screen.
#[derive(Debug, Clone, Copy)]
enum About {
    Clip(Option<ItemId>),
    /// The one in this place of the answer to come.
    Nth(usize),
    /// The first of the answer to come, or the one with the ring.
    Newest(Option<ItemId>),
    Last,
}

struct Press {
    what: Do,
    /// The clips it may be about.
    may: BTreeSet<ItemId>,
    /// There was such a clip all along.
    is_sure: bool,
}

/// How a clip stands in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stands {
    is_listed: bool,
    is_starred: bool,
}

struct Game {
    rig: Rig,
    clips: Vec<ItemId>,
    dice: Dice,
    typed: &'static str,
    filter: FilterTab,
    /// What the store has answered to it since it was asked. The strip may yet get any of these.
    answers: Vec<Vec<ItemId>>,
    log: Vec<String>,
}

impl Game {
    fn new(seed: u64) -> Self {
        let mut other = Elsewhere::new();
        let copy = |n| other.copy_text(&format!("{} {n}", ["red", "blue"][n % 2]));
        let clips = (0..CLIPS).map(copy).collect();
        Self {
            clips,
            rig: other.start(),
            dice: Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
            typed: "",
            filter: FilterTab::All,
            answers: Vec::new(),
            log: vec![format!("seed {seed}")],
        }
    }

    /// What the store answers right now to what is being asked.
    fn answer(&self) -> Vec<ItemId> {
        let (store, clock) = (&self.rig.other.store, &self.rig.other.clock);
        let mut query = store.parse_query(self.typed, clock.as_ref()).unwrap();
        query.saved_only = self.filter == FilterTab::Saved;
        let page = store.search(&query, 1_000, 0).unwrap();
        page.items.iter().map(|item| item.id).collect()
    }

    fn ask(&mut self, typed: &'static str, filter: FilterTab) {
        if (self.typed, self.filter) != (typed, filter) {
            (self.typed, self.filter) = (typed, filter);
            self.answers.clear();
        }
    }

    /// Every clip there ever was. One that is erased is not in the store at all.
    fn all(&self) -> BTreeMap<ItemId, Option<Stands>> {
        let stands = |id: &ItemId| {
            let item = self.rig.other.store.get_item(*id).unwrap();
            let stands = item.map(|item| Stands {
                is_listed: item.deleted_at_ms.is_none(),
                is_starred: item.is_saved,
            });
            (*id, stands)
        };
        self.clips.iter().map(stands).collect()
    }

    fn key(&mut self, key: Key, mods: Mods) {
        self.log.push(format!("{key:?}"));
        self.rig.rt.update(move |s, tx| {
            s.handle_key_capture(&KeyEvent { key, mods }, tx);
        });
    }

    fn toggle(&mut self) {
        self.log.push("open or close".to_owned());
        self.rig.toggle();
        self.ask("", FilterTab::All);
    }

    fn arrive(&mut self) {
        let text = format!("{} {}", self.dice.pick(&["red", "blue"]), self.clips.len());
        self.clips.push(self.rig.other.copy_text(&text));
        if self.dice.roll(3) > 0 {
            self.rig.announce_change();
        }
        self.log.push(format!("arrives: {text}"));
    }

    fn something_happens(&mut self) {
        // Nobody can type into a shelf that is closed.
        let kinds = if self.rig.rt.state.is_open() { 12 } else { 7 };
        match self.dice.roll(kinds) {
            0 | 1 => self.arrive(),
            2 => {
                let listed = self.answer();
                if listed.len() > 5 {
                    let id = listed[self.dice.roll(5)];
                    let clock = self.rig.other.clock.clone();
                    let gone = self.rig.other.store.erase_item(id, clock.as_ref());
                    assert_eq!(gone.unwrap().erased, 1);
                    self.log.push(format!("erased elsewhere: {id}"));
                }
            }
            3..=5 => self.rig.turn(),
            6 => self.toggle(),
            7 => {
                let text = self.dice.pick(&["", "red", "blue", "1"]);
                self.ask(text, self.filter);
                self.log.push(format!("types {text:?}"));
                self.rig
                    .rt
                    .update(move |s, _| s.search_edit = rune::TextEdit::new(text));
            }
            8 => {
                let tab = self.dice.pick(&[FilterTab::All, FilterTab::Saved]);
                let next = if tab != FilterTab::All && self.filter == tab {
                    FilterTab::All
                } else {
                    tab
                };
                self.ask(self.typed, next);
                self.log.push(format!("{tab:?} -> {next:?}"));
                self.rig.rt.update(move |s, tx| {
                    s.dispatch_filter(crate::filters::FilterEvent::SetKind(tab), tx);
                });
            }
            9 | 10 => {
                let key = self
                    .dice
                    .pick(&[Key::Down, Key::Up, Key::End, Key::Home, Key::Down]);
                self.key(key, Mods::default());
            }
            _ => self.key(Key::Command('z'), command()),
        }
        self.answers.push(self.answer());
    }

    /// Presses a key about a clip.
    fn press(&mut self) -> (Do, About) {
        let number = self.dice.roll(3);
        let shift = Mods {
            shift: true,
            ..command()
        };
        let (what, is_number, key, mods) = match self.dice.roll(8) {
            0 => (Do::Use, false, Key::Enter, Mods::default()),
            1 => {
                let digit = ['1', '2', '3'][number];
                (Do::Use, true, Key::Command(digit), command())
            }
            2 | 3 => (Do::Use, false, Key::Command('c'), command()),
            4 | 5 => (Do::Star, false, Key::Command('s'), command()),
            _ => (Do::Delete, false, Key::Backspace, shift),
        };
        self.rig.rt.update(|s, tx| s.search_if_edited(tx));
        let seen = self.rig.rt.state.seen();
        let about = match (is_number, seen.is_outdated) {
            (true, true) => About::Nth(number),
            (true, false) => About::Clip(self.rig.order().get(number).copied()),
            _ if seen.seeking_end => About::Last,
            _ if seen.chose => About::Clip(seen.ringed),
            (false, true) => About::Nth(0),
            _ if what == Do::Use && seen.is_unread => About::Newest(seen.ringed),
            _ => About::Clip(seen.ringed),
        };
        self.log.push(format!("{seen:?}, so {about:?}"));
        self.key(key, mods);
        (what, about)
    }

    fn wait(&mut self) {
        self.rig.await_worker();
        self.rig
            .until("nothing is under way", |r| r.rt.state.is_settled());
        self.rig.await_worker();
        for _ in 0..15 {
            self.rig.turn();
        }
        self.rig.await_worker();
    }

    fn round(&mut self) {
        if !self.rig.rt.state.is_open() {
            self.toggle();
        }
        self.answers = vec![self.answer()];
        for _ in 0..self.dice.roll(5) {
            self.something_happens();
        }
        if !self.rig.rt.state.is_open() {
            return self.wait();
        }
        let before = self.all();
        let writes = self.rig.desk.change_count().unwrap();
        let mut asked = Vec::new();
        for _ in 0..=self.dice.roll(3) {
            if !self.rig.rt.state.is_open() {
                break;
            }
            asked.push(self.press());
            match self.dice.roll(4) {
                0 => self.arrive(),
                1 => self.rig.turn(),
                _ => {}
            }
            self.answers.push(self.answer());
        }
        self.wait();
        self.answers.push(self.answer());
        let answers = &self.answers;
        // Each of the other keys may have taken a clip away, and one may have arrived with it.
        let slack = asked.len();
        let near = |at: usize| {
            let nearest = answers.iter().flat_map(|all| all.iter().take(at + slack));
            nearest.copied().collect::<BTreeSet<_>>()
        };
        let may = |about| match about {
            About::Clip(id) => id.into_iter().collect(),
            About::Nth(at) => near(at),
            About::Newest(ringed) => near(0).into_iter().chain(ringed).collect(),
            About::Last => {
                let last = answers.iter().flat_map(|all| all.iter().rev().take(slack));
                last.copied().collect()
            }
        };
        let presses: Vec<Press> = asked
            .iter()
            .map(|&(what, about)| Press {
                what,
                may: may(about),
                is_sure: match about {
                    About::Clip(id) => id.is_some(),
                    About::Nth(at) => answers.iter().all(|all| all.len() > at),
                    About::Newest(_) | About::Last => answers.iter().all(|all| !all.is_empty()),
                },
            })
            .collect();
        self.check(&presses, &before, writes);
    }

    fn check(&mut self, presses: &[Press], before: &BTreeMap<ItemId, Option<Stands>>, writes: i64) {
        let after = self.all();
        let may = |what: Do, id: &ItemId| {
            let mut asked = presses.iter().filter(|p| p.what == what);
            asked.any(|p| p.may.contains(id))
        };
        let log = || self.log[self.log.len().saturating_sub(25)..].join("\n");
        let changed = |what: Do| {
            // A clip that arrived since is listed and has no star.
            let new = Some(Stands {
                is_listed: true,
                is_starred: false,
            });
            let clips = after.iter().filter_map(|(id, is)| {
                let (was, is) = (before.get(id).copied().unwrap_or(new)?, (*is)?);
                let is_changed = match what {
                    Do::Star => was.is_starred != is.is_starred,
                    Do::Delete => was.is_listed && !is.is_listed,
                    Do::Use => false,
                };
                is_changed.then_some(*id)
            });
            clips.collect::<Vec<_>>()
        };
        for what in [Do::Star, Do::Delete] {
            for id in changed(what) {
                assert!(may(what, &id), "{what:?} {id}:\n{}", log());
            }
        }
        let is_written = self.rig.desk.change_count().unwrap() != writes;
        if is_written {
            let text = self.rig.clipboard_text();
            let store = &self.rig.other.store;
            let same = |id: &ItemId| {
                let item = store.get_item(*id).unwrap();
                item.is_some_and(|item| item.preview_text == text)
            };
            let mut asked = presses.iter().filter(|p| p.what == Do::Use);
            let is_asked = asked.any(|p| p.may.iter().any(same));
            assert!(is_asked, "{text} is on the clipboard:\n{}", log());
        }
        if let [only] = presses
            && only.is_sure
        {
            let did_it = is_written || !changed(only.what).is_empty();
            let said = self.rig.rt.state.notice.is_some();
            assert!(did_it || said, "{:?} did nothing:\n{}", only.what, log());
        }
    }
}

#[test]
fn in_any_order_only_the_clip_a_key_was_pressed_for_is_touched() {
    std::thread::scope(|s| {
        for seed in 1..=3 {
            s.spawn(move || {
                let mut game = Game::new(seed);
                for _ in 0..ROUNDS {
                    game.round();
                }
            });
        }
    });
}
