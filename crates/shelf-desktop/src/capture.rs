//! Reads what was copied, on a thread of its own.
//!
//! An app may take seconds to hand over what was copied from it, or never answer. Neither the
//! window nor a search should wait for that.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use shelf_platform::{ClipboardBackend, ClipboardSnapshot};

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
        on_copy: impl Fn(ClipboardSnapshot) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (ask, asked) = mpsc::channel();
        std::thread::Builder::new()
            .name("shelf-capture".into())
            .spawn(move || {
                while asked.recv().is_ok() {
                    if let Some(snapshot) = read(clipboard.as_ref(), &asked) {
                        on_copy(snapshot);
                    }
                }
            })?;
        Ok(Self { ask })
    }

    pub(crate) fn look(&self) {
        self.ask.send(()).ok();
    }
}

fn read(clipboard: &dyn ClipboardBackend, asked: &Receiver<()>) -> Option<ClipboardSnapshot> {
    let mut waits = LOOK_AGAIN.iter();
    loop {
        // One read answers everything asked before it starts.
        while asked.try_recv().is_ok() {}
        match clipboard.read_snapshot() {
            Ok(snapshot) if !snapshot.items.is_empty() => return Some(snapshot),
            Ok(_) => {}
            Err(err) => eprintln!("shelf-desktop: could not read the clipboard ({err})"),
        }
        match asked.recv_timeout(*waits.next()?) {
            // Something new was copied, so start counting again.
            Ok(()) => waits = LOOK_AGAIN.iter(),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
}
