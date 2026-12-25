//! How long the things a person waits for took, measured inside the running app. Durations only: no
//! clip, no app name, no search word.
//!
//! Each kind keeps its last 1,000. The worker puts them in `timings.json` in the data folder while the
//! app rests, which `shelf status --timings` and `make climb AREA=open` read.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::Instant;

/// File name inside the data folder. `shelf-cli` reads the same one.
pub(crate) const TIMINGS_FILE: &str = "timings.json";
const KEPT: usize = 1_000;

/// A wait, from what the person did to what they saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wait {
    /// Shelf being asked to open to the first frame with its pictures in it.
    Open,
    /// Shelf being asked to open to the very first rendered frame (before pictures settle).
    OpenFrame,
    /// Arrow key to the frame with the next clip lit.
    Step,
    /// Keystroke in the search box to the frame with its results.
    Search,
    /// Return to the paste keys being sent.
    Paste,
    /// Shelf being asked to close to the window actually hiding.
    Close,
}

const ALL: [(Wait, &str); 6] = [
    (Wait::Open, "open"),
    (Wait::OpenFrame, "open_frame"),
    (Wait::Step, "step"),
    (Wait::Search, "search"),
    (Wait::Paste, "paste"),
    (Wait::Close, "close"),
];

/// A frame is only lent the state it was drawn from, so this can be written to through a shared one.
#[derive(Debug, Default)]
pub(crate) struct Timings(RefCell<Waits>);

#[derive(Debug, Default)]
struct Waits {
    has_news: bool,
    started: [Option<Instant>; ALL.len()],
    took_ms: [VecDeque<f64>; ALL.len()],
}

impl Timings {
    /// The person did something. A second start before the end begins again.
    pub(crate) fn start(&self, wait: Wait) {
        self.0.borrow_mut().started[wait as usize] = Some(now());
    }

    /// They see the result now. Says nothing about a wait that did not start.
    pub(crate) fn end(&self, wait: Wait) {
        let mut waits = self.0.borrow_mut();
        let Some(start) = waits.started[wait as usize].take() else {
            return;
        };
        waits.has_news = true;
        let took = &mut waits.took_ms[wait as usize];
        took.truncate(KEPT - 1);
        took.push_front(start.elapsed().as_secs_f64() * 1_000.0);
    }

    /// Drops an in-flight wait so an aborted or timed-out action does not bleed into a later one.
    pub(crate) fn cancel(&self, wait: Wait) {
        self.0.borrow_mut().started[wait as usize] = None;
    }

    /// Everything kept, as the file has it, if there is anything new since the last time.
    pub(crate) fn news(&self) -> Option<String> {
        let mut waits = self.0.borrow_mut();
        if !std::mem::take(&mut waits.has_news) {
            return None;
        }
        let all: serde_json::Map<String, serde_json::Value> = ALL
            .iter()
            .map(|(wait, name)| {
                let took: Vec<f64> = waits.took_ms[*wait as usize]
                    .iter()
                    .map(|ms| (ms * 1_000.0).round() / 1_000.0)
                    .collect();
                ((*name).to_owned(), took.into())
            })
            .collect();
        Some(serde_json::Value::from(all).to_string())
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(time): measuring real waits is the point"
)]
fn now() -> Instant {
    Instant::now()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_are_kept_apart_and_told_once() {
        let timings = Timings::default();
        assert_eq!(timings.news(), None);
        timings.start(Wait::Open);
        timings.start(Wait::OpenFrame);
        timings.end(Wait::OpenFrame);
        timings.end(Wait::Open);
        timings.end(Wait::Open);
        for _ in 0..KEPT + 5 {
            timings.start(Wait::Step);
            timings.end(Wait::Step);
        }
        timings.start(Wait::Paste);
        timings.start(Wait::Close);
        timings.end(Wait::Close);
        let said: serde_json::Value = serde_json::from_str(&timings.news().unwrap()).unwrap();
        let times = |name: &str| said[name].as_array().unwrap().len();
        assert_eq!(
            [
                times("open"),
                times("open_frame"),
                times("step"),
                times("search"),
                times("paste"),
                times("close"),
            ],
            [1, 1, KEPT, 0, 0, 1]
        );
        assert_eq!(timings.news(), None);
    }

    #[test]
    fn cancel_drops_inflight_wait() {
        let timings = Timings::default();
        timings.start(Wait::Close);
        timings.cancel(Wait::Close);
        timings.end(Wait::Close);
        assert_eq!(timings.news(), None);
    }
}
