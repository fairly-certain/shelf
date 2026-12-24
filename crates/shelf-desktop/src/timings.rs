//! How long the things a person waits for took, measured inside the running app. Durations only: no
//! clip, no app name, no search word.
//!
//! Each kind keeps its last 1,000. [`Timings::save`] puts them in `timings.json` in the data folder,
//! which `shelf status --timings` and `make climb AREA=open` read.

use std::collections::VecDeque;
use std::path::Path;
use std::time::Instant;

/// File name inside the data folder. `shelf-cli` reads the same one.
pub(crate) const TIMINGS_FILE: &str = "timings.json";
const KEPT: usize = 1_000;

/// A wait, from what the person did to what they saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wait {
    /// Hotkey to the first frame showing the right clips, pictures included.
    Open,
    /// Arrow key to the frame with the next clip lit.
    Step,
    /// Keystroke in the search box to the frame with its results.
    Search,
    /// Return to the paste keys being sent.
    Paste,
    /// The system saying the clipboard changed to the clip being searchable.
    Capture,
    /// One frame to the next while the list is moving.
    Scroll,
}

const ALL: [(Wait, &str); 6] = [
    (Wait::Open, "open"),
    (Wait::Step, "step"),
    (Wait::Search, "search"),
    (Wait::Paste, "paste"),
    (Wait::Capture, "capture"),
    (Wait::Scroll, "scroll"),
];

#[derive(Debug, Default)]
pub(crate) struct Timings {
    started: [Option<Instant>; ALL.len()],
    took_ms: [VecDeque<f64>; ALL.len()],
}

impl Timings {
    /// The person did something. A second start before the end begins again.
    pub(crate) fn start(&mut self, wait: Wait) {
        self.started[wait as usize] = Some(now());
    }

    /// They saw the result now.
    pub(crate) fn end(&mut self, wait: Wait) {
        self.end_at(wait, now());
    }

    /// They saw the result at `at`, for a frame whose time on screen the system reports.
    pub(crate) fn end_at(&mut self, wait: Wait, at: Instant) {
        if let Some(start) = self.started[wait as usize].take() {
            let took = &mut self.took_ms[wait as usize];
            took.truncate(KEPT - 1);
            took.push_front(at.saturating_duration_since(start).as_secs_f64() * 1_000.0);
        }
    }

    /// It came to nothing, so it says nothing about speed.
    pub(crate) fn forget(&mut self, wait: Wait) {
        self.started[wait as usize] = None;
    }

    /// Writes everything kept. Call it when nobody is waiting, such as from `on_rest`.
    pub(crate) fn save(&self, data_dir: &Path) -> std::io::Result<()> {
        let all: serde_json::Map<String, serde_json::Value> = ALL
            .iter()
            .map(|(wait, name)| {
                let took: Vec<f64> = self.took_ms[*wait as usize]
                    .iter()
                    .map(|ms| (ms * 1_000.0).round() / 1_000.0)
                    .collect();
                ((*name).to_owned(), took.into())
            })
            .collect();
        let text = serde_json::Value::from(all).to_string();
        shelf_store::durable::write_atomic(&data_dir.join(TIMINGS_FILE), text.as_bytes())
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
    use std::time::Duration;

    #[test]
    fn waits_are_kept_apart_newest_first_and_saved_by_name() {
        let mut timings = Timings::default();
        timings.start(Wait::Open);
        let opened = timings.started[Wait::Open as usize].unwrap();
        timings.start(Wait::Paste);
        timings.forget(Wait::Paste);
        timings.end(Wait::Paste);
        timings.end_at(Wait::Open, opened + Duration::from_micros(12_345));
        timings.end(Wait::Open);
        for _ in 0..KEPT + 5 {
            timings.start(Wait::Step);
            timings.end(Wait::Step);
        }
        assert_eq!(timings.took_ms[Wait::Step as usize].len(), KEPT);

        let dir = tempfile::tempdir().unwrap();
        timings.save(dir.path()).unwrap();
        let text = std::fs::read_to_string(dir.path().join(TIMINGS_FILE)).unwrap();
        let saved: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(saved["open"], serde_json::json!([12.345]));
        assert_eq!(saved["paste"], serde_json::json!([]));
    }
}
