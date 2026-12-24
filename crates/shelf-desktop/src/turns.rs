//! Debug builds say when the main thread was busy for longer than a frame can spare.

use std::time::{Duration, Instant};

use rune::App;

use crate::state::ShelfState;

/// Anything longer than this shows as a stutter on a 120 Hz display.
const LIMIT: Duration = Duration::from_millis(8);

/// Times one turn of the main thread: an event, a wake or a frame.
#[derive(Debug, Default)]
pub(crate) struct Turns {
    began: Option<Instant>,
    /// What this turn is for, set by whichever hook runs.
    pub(crate) doing: &'static str,
    /// Turns over the limit so far.
    pub(crate) slow: u32,
}

/// Reports every turn over [`LIMIT`] on standard error.
#[expect(
    clippy::disallowed_methods,
    reason = "home(time): measures real elapsed time, which no fake clock can"
)]
pub(crate) fn report_slow_ones(app: App<ShelfState>) -> App<ShelfState> {
    app.turn_scope(
        |s| {
            s.turns.doing = "frame";
            s.turns.began = Some(Instant::now());
        },
        |s| {
            let Some(took) = s.turns.began.take().map(|at| at.elapsed()) else {
                return;
            };
            if took > LIMIT {
                s.turns.slow += 1;
                eprintln!(
                    "shelf-desktop: the main thread was busy for {:.1} ms ({})",
                    took.as_secs_f64() * 1_000.0,
                    s.turns.doing
                );
            }
        },
    )
}
