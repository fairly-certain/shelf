//! Parent side of the helper. For a clipboard read: starts it, enforces the time budget, and assembles what
//! came back into a [`ClipboardSnapshot`] that accounts for every type.

use std::io::BufReader;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::PlatformError;
use crate::macos::context::frontmost_context;
use crate::macos::helper::{MAX_ATTEMPTS, can_serve, draw_args, read_args};
use crate::macos::icon::IconOf;
use crate::macos::wire::{Board, Frame, read_frame};
use crate::macos::workspace::app_info_for_pid;
use crate::traits::{
    ActiveAppInfo, ClipboardRepresentation, ClipboardSnapshot, MissingReason,
    MissingRepresentation, WindowContext,
};

/// How long to wait for a source app.
#[derive(Debug, Clone, Copy)]
pub(super) struct Budget {
    /// For any one type, and for the helper to start.
    pub(super) per_type: Duration,
    /// For everything in one copy.
    pub(super) total: Duration,
}

impl Budget {
    pub(super) const DEFAULT: Self = Self {
        per_type: Duration::from_secs(4),
        total: Duration::from_secs(12),
    };
}

/// While a source app is being slow, how often to check whether something newer was copied.
const SUPERSEDED_CHECK: Duration = Duration::from_millis(250);

/// A read in progress. Survives a killed helper so the next one carries on after the stuck type.
#[derive(Debug)]
struct Partial {
    board: Board,
    /// The app in front, looked up at once because it may quit before its content has arrived.
    source_app: Option<ActiveAppInfo>,
    /// Focused-window context captured at the same instant, skipped for internal/concealed copies.
    window_context: Option<WindowContext>,
    /// One entry per slot, `None` until it is accounted for.
    slots: Vec<Option<Result<Vec<u8>, MissingReason>>>,
    current: Option<usize>,
}

impl Partial {
    fn new(board: Board, front_pid: i32) -> Self {
        let count = board.layout.iter().map(Vec::len).sum();
        let mut slots = Vec::new();
        // Marked copies are never read, so their names are all there is to report.
        slots.resize_with(count, || {
            if board.is_internal || board.is_concealed {
                Some(Ok(Vec::new()))
            } else if board.is_denied {
                Some(Err(MissingReason::Denied))
            } else {
                None
            }
        });
        let window_context = if board.is_internal || board.is_concealed || board.is_denied {
            None
        } else {
            let ctx = frontmost_context(front_pid);
            (!ctx.is_empty()).then_some(ctx)
        };
        Self {
            board,
            source_app: app_info_for_pid(front_pid),
            window_context,
            slots,
            current: None,
        }
    }

    fn first_unread(&self) -> Option<usize> {
        self.slots.iter().position(Option::is_none)
    }

    fn set(&mut self, slot: u32, value: Result<Vec<u8>, MissingReason>) {
        let entry = usize::try_from(slot)
            .ok()
            .and_then(|at| self.slots.get_mut(at));
        if let Some(entry) = entry {
            *entry = Some(value);
        }
        self.current = None;
    }

    /// Records why the slot being read when the helper stopped has no bytes.
    fn give_up_on_current(&mut self, reason: MissingReason) {
        if let Some(at) = self.current.take().or_else(|| self.first_unread()) {
            self.slots[at] = Some(Err(reason));
        }
    }

    fn give_up_on_rest(&mut self) {
        for slot in &mut self.slots {
            slot.get_or_insert(Err(MissingReason::TimedOut));
        }
    }

    fn into_snapshot(self) -> ClipboardSnapshot {
        let mut slots = self.slots.into_iter();
        let mut items = Vec::with_capacity(self.board.layout.len());
        let mut missing = Vec::new();
        for (item_index, names) in self.board.layout.into_iter().enumerate() {
            let mut reps = Vec::with_capacity(names.len());
            let mut has_non_empty_png = false;
            for uti in names {
                match slots.next().flatten() {
                    Some(Ok(bytes)) => {
                        if uti == "public.png" && !bytes.is_empty() {
                            has_non_empty_png = true;
                        }
                        reps.push(ClipboardRepresentation { uti, bytes });
                    }
                    Some(Err(reason)) => missing.push(MissingRepresentation {
                        item_index,
                        uti,
                        reason,
                    }),
                    None => missing.push(MissingRepresentation {
                        item_index,
                        uti,
                        reason: MissingReason::TimedOut,
                    }),
                }
            }
            if has_non_empty_png {
                reps.retain(|rep| rep.uti != "public.tiff");
            }
            items.push(reps);
        }
        ClipboardSnapshot {
            change_count: self.board.change_count,
            items,
            missing,
            source_app: self.source_app,
            window_context: self.window_context,
            is_internal: self.board.is_internal,
            is_concealed: self.board.is_concealed,
        }
    }
}

/// How one helper run ended.
enum RunEnd {
    Finished,
    /// Nothing arrived for [`Budget::per_type`].
    Stuck,
    /// The helper died, after asking for a type if `true`.
    Died(bool),
    /// Something newer was copied while waiting.
    Superseded,
    Unstable,
}

/// Reads pasteboard `name`. The source app has no icon yet.
///
/// `change_count` reads the live counter, which is the one `NSPasteboard` call made here outside
/// the helper. Rune's clipboard watcher already makes it from a background thread.
#[expect(
    clippy::disallowed_methods,
    reason = "home(time): real deadlines on another process"
)]
pub(super) fn read(
    name: &str,
    budget: Budget,
    change_count: &dyn Fn() -> Option<i64>,
) -> Result<ClipboardSnapshot, PlatformError> {
    if !can_serve() {
        return Err(PlatformError::Unavailable(
            "this program must call shelf_platform::run_helper_if_requested() first in main".into(),
        ));
    }
    let mut deadline = Instant::now() + budget.total;
    let mut partial: Option<Partial> = None;
    let mut superseded = 0;
    loop {
        let resume = partial.as_ref().and_then(|p| {
            let slot = p.first_unread()?;
            Some((p.board.change_count, slot))
        });
        let (count, slot) = resume.unwrap_or((0, 0));
        let helper = Helper::start(&read_args(name, count, slot))?;
        let end = helper.run(&mut partial, budget.per_type, deadline, change_count);
        drop(helper);

        match (end, partial.as_mut()) {
            (RunEnd::Superseded, _) if superseded + 1 < MAX_ATTEMPTS => {
                superseded += 1;
                partial = None;
                deadline = Instant::now() + budget.total;
                continue;
            }
            (RunEnd::Unstable | RunEnd::Superseded, _) => {
                return Err(PlatformError::Unavailable(
                    "the clipboard kept changing while it was read".into(),
                ));
            }
            (_, None) => {
                return Err(PlatformError::Unavailable(
                    "the clipboard helper did not answer".into(),
                ));
            }
            (RunEnd::Died(false), Some(_)) => {
                return Err(PlatformError::Unavailable(
                    "the clipboard helper stopped early".into(),
                ));
            }
            (RunEnd::Died(true), Some(p)) => p.give_up_on_current(MissingReason::NotProvided),
            (RunEnd::Stuck, Some(p)) => p.give_up_on_current(MissingReason::TimedOut),
            (RunEnd::Finished, Some(_)) => {}
        }
        if Instant::now() >= deadline
            && let Some(p) = partial.as_mut()
        {
            p.give_up_on_rest();
        }
        if let Some(done) = partial.take_if(|p| p.first_unread().is_none()) {
            if done.board.is_denied && done.slots.is_empty() {
                return Err(PlatformError::PermissionDenied(
                    "macOS is blocking Shelf from reading the clipboard".into(),
                ));
            }
            return Ok(done.into_snapshot());
        }
    }
}

/// Has a helper draw `icon`. `None` if this program cannot start one, or it takes too long.
pub(super) fn drawn_icon(icon: IconOf<'_>) -> Option<Vec<u8>> {
    if !can_serve() {
        return None;
    }
    let helper = Helper::start(&draw_args(icon)).ok()?;
    match helper
        .frames
        .as_ref()?
        .recv_timeout(Budget::DEFAULT.per_type)
    {
        Ok(Frame::Data(_, png)) => Some(png),
        _ => None,
    }
}

/// A running helper process and the thread draining its pipe. Killed and reaped on drop.
struct Helper {
    child: Child,
    frames: Option<Receiver<Frame>>,
    reader: Option<JoinHandle<()>>,
}

impl Helper {
    #[expect(
        clippy::disallowed_methods,
        reason = "home(process): one bounded clipboard helper, killed, reaped and joined on drop"
    )]
    fn start(args: &[String]) -> Result<Self, PlatformError> {
        let mut child = Command::new(std::env::current_exe()?)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdout = child.stdout.take();
        let mut helper = Self {
            child,
            frames: None,
            reader: None,
        };
        let Some(stdout) = stdout else {
            return Err(PlatformError::Unavailable(
                "the clipboard helper has no output pipe".into(),
            ));
        };
        // Room for one frame, so a large copy is not queued twice.
        let (tx, rx) = sync_channel(1);
        helper.frames = Some(rx);
        helper.reader = Some(
            std::thread::Builder::new()
                .name("shelf-clipboard-read".into())
                .spawn(move || {
                    let mut pipe = BufReader::with_capacity(64 * 1024, stdout);
                    while let Ok(frame) = read_frame(&mut pipe) {
                        if tx.send(frame).is_err() {
                            break;
                        }
                    }
                })?,
        );
        Ok(helper)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "home(time): real deadlines on another process"
    )]
    fn run(
        &self,
        partial: &mut Option<Partial>,
        per_type: Duration,
        deadline: Instant,
        change_count: &dyn Fn() -> Option<i64>,
    ) -> RunEnd {
        let Some(frames) = self.frames.as_ref() else {
            return RunEnd::Died(false);
        };
        let mut listed = false;
        let mut asked = false;
        let mut give_up_at = deadline.min(Instant::now() + per_type);
        loop {
            let wait = give_up_at.saturating_duration_since(Instant::now());
            let frame = match frames.recv_timeout(wait.min(SUPERSEDED_CHECK)) {
                Ok(frame) => frame,
                Err(RecvTimeoutError::Disconnected) => return RunEnd::Died(asked),
                Err(RecvTimeoutError::Timeout) => {
                    if listed
                        && let Some(p) = partial.as_ref()
                        && change_count().is_some_and(|now| now != p.board.change_count)
                    {
                        return RunEnd::Superseded;
                    }
                    if Instant::now() >= give_up_at {
                        return RunEnd::Stuck;
                    }
                    continue;
                }
            };
            give_up_at = deadline.min(Instant::now() + per_type);
            match (frame, partial.as_mut()) {
                (Frame::Board { board, front_pid }, known) => {
                    listed = true;
                    if known.is_none_or(|p| p.board != board) {
                        *partial = Some(Partial::new(board, front_pid));
                    }
                }
                (Frame::Begin(slot), Some(p)) => {
                    asked = true;
                    p.current = usize::try_from(slot).ok();
                }
                (Frame::Data(slot, bytes), Some(p)) => p.set(slot, Ok(bytes)),
                (Frame::Missing(slot, reason), Some(p)) => p.set(slot, Err(reason)),
                (Frame::End, _) => return RunEnd::Finished,
                (Frame::Unstable, _) => return RunEnd::Unstable,
                // The helper always lists before it reads.
                (_, None) => return RunEnd::Died(false),
            }
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // Closing the channel frees the reader if it is mid-send; killing the child ends the pipe.
        self.frames = None;
        drop(self.child.kill());
        drop(self.child.wait());
        if let Some(reader) = self.reader.take() {
            drop(reader.join());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macos::workspace::MacWorkspace;
    use crate::traits::ActiveAppBackend;

    /// An ignored app may quit while its content is on the way, and must still be ignored.
    #[test]
    fn the_source_app_is_looked_up_before_the_content_arrives() {
        let front = MacWorkspace.frontmost_pid().expect("no app is in front");
        let read = Partial::new(Board::default(), front);
        let app = read.into_snapshot().source_app.expect("no source app");
        assert_eq!(app.pid, front);
        assert!(!app.bundle_id.is_empty());
    }

    #[test]
    fn drops_redundant_tiff_only_when_same_item_has_non_empty_png() {
        let board = Board {
            layout: vec![
                vec!["public.tiff".into(), "public.png".into()],
                vec!["public.png".into(), "public.tiff".into()],
                vec!["public.png".into(), "public.tiff".into()],
                vec!["public.tiff".into()],
            ],
            ..Board::default()
        };
        let partial = Partial {
            board,
            source_app: None,
            window_context: None,
            slots: vec![
                // Item 0: TIFF before non-empty PNG -> TIFF dropped.
                Some(Ok(b"tiff-0".to_vec())),
                Some(Ok(b"png-0".to_vec())),
                // Item 1: empty PNG + TIFF -> TIFF kept.
                Some(Ok(Vec::new())),
                Some(Ok(b"tiff-1".to_vec())),
                // Item 2: failed PNG + TIFF -> TIFF kept and MissingReason preserved.
                Some(Err(MissingReason::TimedOut)),
                Some(Ok(b"tiff-2".to_vec())),
                // Item 3: TIFF only -> TIFF kept.
                Some(Ok(b"tiff-3".to_vec())),
            ],
            current: None,
        };
        let snap = partial.into_snapshot();
        let names: Vec<Vec<&str>> = snap
            .items
            .iter()
            .map(|item| item.iter().map(|r| r.uti.as_str()).collect())
            .collect();
        assert_eq!(
            names,
            vec![
                vec!["public.png"],
                vec!["public.png", "public.tiff"],
                vec!["public.tiff"],
                vec!["public.tiff"],
            ]
        );
        assert_eq!(
            snap.missing,
            vec![MissingRepresentation {
                item_index: 2,
                uti: "public.png".into(),
                reason: MissingReason::TimedOut,
            }]
        );
    }
}
