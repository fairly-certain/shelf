//! Reads what was copied, on a thread of its own.
//!
//! An app may take seconds to hand over what was copied from it, or never answer. Neither the
//! window nor a search should wait for that.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use shelf_platform::{ClipboardBackend, ClipboardSnapshot, PlatformError};

/// A copy is often two steps: clear, then write. If nothing is there yet, look again after these.
const LOOK_AGAIN: [Duration; 2] = [Duration::from_millis(250), Duration::from_secs(1)];

/// Asks for the clipboard to be read. Asking again while a read is under way leads to one more
/// read, however often it is asked.
#[derive(Debug, Clone)]
pub(crate) struct Capture {
    ask: Sender<()>,
}

impl Capture {
    /// The thread ends by itself once every [`Capture`] is gone. Nothing waits for it, because the
    /// read it is in may be stuck on another app.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(spawn): Capture owns this thread, which ends when its sender is dropped"
    )]
    pub(crate) fn spawn(
        clipboard: Box<dyn ClipboardBackend>,
        on_copy: impl Fn(Result<ClipboardSnapshot, PlatformError>) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (ask, asked) = mpsc::channel();
        std::thread::Builder::new()
            .name("shelf-capture".into())
            .spawn(move || {
                while asked.recv().is_ok() {
                    if let Some(copy) = read(clipboard.as_ref(), &asked) {
                        on_copy(copy);
                    }
                }
            })?;
        Ok(Self { ask })
    }

    pub(crate) fn look(&self) {
        self.ask.send(()).ok();
    }
}

/// The copy that is there now, or why it could not be read. `None` if someone emptied the clipboard.
fn read(
    clipboard: &dyn ClipboardBackend,
    asked: &Receiver<()>,
) -> Option<Result<ClipboardSnapshot, PlatformError>> {
    let mut waits = LOOK_AGAIN.iter();
    loop {
        // One read answers everything asked before it starts.
        while asked.try_recv().is_ok() {}
        let failed = match clipboard.read_snapshot() {
            // A marked copy may come without its items, and there is nothing more to wait for.
            Ok(copy) if copy.is_internal || copy.is_concealed || !copy.items.is_empty() => {
                return Some(Ok(copy));
            }
            Ok(_) => None,
            Err(err) => Some(Err(err)),
        };
        let Some(wait) = waits.next() else {
            return failed;
        };
        match asked.recv_timeout(*wait) {
            // Something new was copied, so start counting again.
            Ok(()) => waits = LOOK_AGAIN.iter(),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use shelf_platform::{ClipboardRepresentation, PlatformError};

    use super::*;

    type Answer = Result<ClipboardSnapshot, PlatformError>;

    /// Answers each read with the next of these, and with nothing once they run out.
    struct Scripted(RefCell<Vec<Answer>>);

    impl Scripted {
        fn new(mut answers: Vec<Answer>) -> Self {
            answers.reverse();
            Self(RefCell::new(answers))
        }
    }

    impl ClipboardBackend for Scripted {
        fn change_count(&self) -> Result<i64, PlatformError> {
            Ok(1)
        }
        fn read_snapshot(&self) -> Answer {
            self.0
                .borrow_mut()
                .pop()
                .unwrap_or_else(|| Ok(ClipboardSnapshot::default()))
        }
        fn write_representations(
            &self,
            _: &[ClipboardRepresentation],
            _: bool,
        ) -> Result<i64, PlatformError> {
            Ok(1)
        }
    }

    /// On Linux, Shelf's own writes are read back as marked and without any items.
    #[test]
    fn shelfs_own_write_is_read_once() {
        let own = ClipboardSnapshot {
            is_internal: true,
            ..ClipboardSnapshot::default()
        };
        let clipboard = Scripted::new(vec![Ok(own.clone()), Ok(own)]);
        let (_ask, asked) = mpsc::channel();
        let _ = read(&clipboard, &asked);
        assert_eq!(clipboard.0.borrow().len(), 1, "read again for nothing");
    }
}
