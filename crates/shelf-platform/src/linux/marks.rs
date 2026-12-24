//! Notices a password manager's marker as soon as it appears, even while a read is waiting for a
//! slow app.
//!
//! When an app closes, GNOME keeps its copy on the clipboard but not its marker. A password copied
//! and left behind like that during one slow read would look like any other text to the next.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use rune_x11::Event;
use rune_x11::xfixes::SelectionEventMask;
use rune_x11::xproto::{CreateWindowAux, WindowClass};

use crate::linux::mime::is_concealed;
use crate::linux::x11::X11;

/// A copy that was marked as a password or as throwaway, by the types it offered.
#[derive(Debug)]
pub(crate) struct Marked {
    pub(crate) types: Vec<String>,
    /// When its marker was last seen.
    pub(crate) at: Instant,
}

struct Marks {
    watching: bool,
    last_change: Option<Instant>,
    marked: Option<Marked>,
    /// Whether something was copied after `marked`.
    is_replaced: bool,
}

static MARKS: Mutex<Marks> = Mutex::new(Marks {
    watching: false,
    last_change: None,
    marked: None,
    is_replaced: false,
});

fn marks() -> MutexGuard<'static, Marks> {
    MARKS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The marked copy that is on the clipboard, or was until the copy that is there now. Returned
/// once.
pub(crate) fn take() -> Option<Marked> {
    marks().marked.take()
}

/// When the clipboard last changed, or now if nothing is watching.
#[expect(
    clippy::disallowed_methods,
    reason = "home(time): compared only with other times in this process"
)]
pub(crate) fn last_change() -> Instant {
    let marks = marks();
    marks
        .last_change
        .filter(|_| marks.watching)
        .unwrap_or_else(Instant::now)
}

/// Starts watching X11, unless that is already happening. Compositors that Shelf reaches over
/// Wayland keep nothing for an app that has closed, so there it does nothing.
#[expect(
    clippy::disallowed_methods,
    reason = "home(thread): lives as long as the process or its X server, and sleeps between copies"
)]
pub(crate) fn watch() {
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    let mut marks = marks();
    if marks.watching || set("WAYLAND_DISPLAY") || !set("DISPLAY") {
        return;
    }
    let Some(watcher) = Watcher::open() else {
        return;
    };
    marks.watching = std::thread::Builder::new()
        .name("shelf-clipboard-marks".into())
        .spawn(move || {
            while watcher.step().is_some() {}
            self::marks().watching = false;
        })
        .is_ok();
}

struct Watcher {
    server: X11,
    window: u32,
    clipboard: u32,
    targets: u32,
}

impl Watcher {
    fn open() -> Option<Self> {
        let server = X11::connect()?;
        let intern = |name: &[u8]| {
            Some(
                server
                    .conn
                    .intern_atom(false, name)
                    .ok()?
                    .reply()
                    .ok()?
                    .atom,
            )
        };
        let (clipboard, targets) = (intern(b"CLIPBOARD")?, intern(b"TARGETS")?);
        let window = server.conn.generate_id().ok()?;
        let (kind, options) = (WindowClass::INPUT_ONLY, CreateWindowAux::new());
        server
            .conn
            .create_window(0, window, server.root, 0, 0, 1, 1, 0, kind, 0, &options)
            .ok()?
            .check()
            .ok()?;
        server.conn.xfixes_query_version(5, 0).ok()?.reply().ok()?;
        server
            .conn
            .xfixes_select_selection_input(
                window,
                clipboard,
                SelectionEventMask::SET_SELECTION_OWNER,
            )
            .ok()?
            .check()
            .ok()?;
        Some(Self {
            server,
            window,
            clipboard,
            targets,
        })
    }

    /// Waits for one event. `None` once the X server has gone.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(time): when a marker was seen, compared only with this process's own reads"
    )]
    fn step(&self) -> Option<()> {
        let conn = &self.server.conn;
        match conn.wait_for_event() {
            // Asks what was copied. An app that never answers holds nothing up: the next copy
            // arrives here just the same.
            Ok(Event::XfixesSelectionNotify(_)) => {
                {
                    let mut marks = marks();
                    marks.last_change = Some(Instant::now());
                    if marks.is_replaced {
                        marks.marked = None;
                    }
                    marks.is_replaced = true;
                }
                conn.convert_selection(
                    self.window,
                    self.clipboard,
                    self.targets,
                    self.targets,
                    rune_x11::CURRENT_TIME,
                )
                .ok()?
                .ignore_error();
                conn.flush().ok()?;
            }
            Ok(Event::SelectionNotify(answer)) if answer.property != rune_x11::NONE => {
                let types: Vec<String> = self
                    .server
                    .numbers(self.window, "TARGETS")
                    .into_iter()
                    .filter_map(|atom| conn.get_atom_name(atom).ok()?.reply().ok())
                    .map(|reply| String::from_utf8_lossy(&reply.name).into_owned())
                    .collect();
                if types.iter().any(|name| is_concealed(name)) {
                    let at = Instant::now();
                    let mut marks = marks();
                    marks.marked = Some(Marked { types, at });
                    marks.is_replaced = false;
                }
            }
            Err(rune_x11::ConnectionError::ConnectionClosed) => return None,
            _ => {}
        }
        Some(())
    }
}
