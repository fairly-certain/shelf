//! Remembers which copy was marked as a password, so that it is still known once the mark is gone.
//!
//! When an app closes, GNOME keeps the text it copied on the clipboard but not its marker, and the
//! password comes back looking like any other text. So a thread watches the X11 clipboard and, as
//! soon as a marker appears, asks for what was copied and keeps a keyed hash of it. It goes on
//! doing that while a read is waiting for a slow app, and it waits as long as the marked app needs.
//!
//! One Shelf at a time also shows what it knows on its own X11 window, for a `shelf` command that
//! starts after the marker has gone.

use std::fs::File;
use std::io::Read;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use blake3::{Hash, Hasher};
use rune_x11::Event;
use rune_x11::xfixes::SelectionEventMask;
use rune_x11::xproto::{AtomEnum, ClientMessageEvent, EventMask, PropMode, Property};

use crate::linux::mime::{KEPT_TEXT_BYTES, MIME_TEXT, is_concealed, is_plain_text, kept_type};
use crate::linux::x11::X11;

/// How soon after an app closes GNOME puts back what it kept. It takes about a millisecond, unless
/// the machine is so busy that GNOME itself stands still.
const PUT_BACK_WITHIN: Duration = Duration::from_secs(10);
/// How long to wait for the watching thread, which answers in well under a millisecond.
const CATCH_UP: Duration = Duration::from_millis(500);
/// Owned by the Shelf that shows what it knows, and the property it shows it in.
const WATCHER: &[u8] = b"_FAIRLYCERTAIN_SHELF_CLIPBOARD_WATCHER";
/// Shown when there is a marked copy whose content is not known.
const UNREAD: &[u8] = b"?";

/// One copy, as the display server announced it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Arrival {
    /// Counts up from 1 for what was there when watching began. 0 when nothing is watching.
    pub(crate) serial: u64,
    /// GNOME holds it: a Wayland app's copy, or what it kept of an app that has closed.
    by_gnome: bool,
    /// GNOME put it there because an X11 app had just closed.
    pub(crate) is_put_back: bool,
    /// It may be what is left of a copy whose app closed before it said what types it offered, and
    /// so before anyone could see a marker.
    may_be_unheard: bool,
}

impl Arrival {
    /// Whether GNOME may have put this there because the app that copied `earlier` closed. For a
    /// Wayland app it does not say.
    const fn may_replace(self, earlier: Self) -> bool {
        self.is_put_back || (self.by_gnome && earlier.by_gnome)
    }

    /// Whether this, offering `types`, is what GNOME kept of `earlier`, which offered `offered` and
    /// came just before it. After a Wayland app, another one that copies a single type looks the
    /// same, so there the content has to be compared as well.
    pub(crate) fn is_left_of(self, earlier: Self, types: &[String], offered: &[String]) -> bool {
        self.serial == earlier.serial + 1
            && self.may_replace(earlier)
            && is_all_that_is_left(types, offered)
    }
}

/// A copy that was marked as a password or as throwaway.
#[derive(Debug)]
struct Secret {
    /// Serial 0 when it is from before this process was watching.
    arrival: Arrival,
    types: Vec<String>,
    /// See [`hash_of_start`]. `None` until its app hands it over, which may be never.
    hash: Option<Hash>,
    /// The first copy after it that is known to have no marker.
    followed_by: Option<u64>,
}

/// What an unmarked copy is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Ordinary,
    /// What is left of a marked copy.
    Secret,
    /// It looks like what GNOME keeps of a closed app, and no Shelf saw enough of it to be sure.
    CannotTell,
}

#[derive(Debug)]
pub(crate) struct Marks {
    pub(crate) key: [u8; 32],
    pub(crate) now: Arrival,
    /// The last copy that said what types it offered.
    heard: u64,
    secret: Option<Secret>,
    server: Option<Arc<Server>>,
    asked: u32,
    answered: u32,
}

static MARKS: Mutex<Marks> = Mutex::new(Marks::UNWATCHED);
static CAUGHT_UP: Condvar = Condvar::new();

pub(crate) fn marks() -> MutexGuard<'static, Marks> {
    MARKS.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Marks {
    const UNWATCHED: Self = Self {
        key: [0; 32],
        now: Arrival {
            serial: 0,
            by_gnome: false,
            is_put_back: false,
            may_be_unheard: false,
        },
        heard: 0,
        secret: None,
        server: None,
        asked: 0,
        answered: 0,
    };

    /// Starts from what another Shelf has `shown`. `None` when there is no other.
    pub(crate) fn starting(key: [u8; 32], shown: Option<&[u8]>) -> Self {
        let mut marks = Self {
            key,
            ..Self::UNWATCHED
        };
        let hash = match shown {
            Some([]) => return marks,
            Some(shown) => shown.split_first_chunk().and_then(|(key, hash)| {
                marks.key = *key;
                Hash::from_slice(hash).ok()
            }),
            None => None,
        };
        marks.secret = Some(Secret {
            arrival: Arrival {
                by_gnome: true,
                ..Arrival::default()
            },
            types: vec![MIME_TEXT.to_owned()],
            hash,
            followed_by: Some(1),
        });
        marks
    }

    /// What a Shelf that starts now should know.
    pub(crate) fn shown(&self) -> Vec<u8> {
        match &self.secret {
            _ if self.now.may_be_unheard => UNREAD.to_vec(),
            Some(Secret {
                hash: Some(hash), ..
            }) => [self.key, *hash.as_bytes()].concat(),
            Some(secret) if secret.may_have_become(self.now) => UNREAD.to_vec(),
            _ => Vec::new(),
        }
    }

    fn show(&self) {
        if let Some(server) = &self.server {
            server.show(&self.shown());
        }
    }

    fn arrived(&mut self, by_gnome: bool, is_put_back: bool) -> Arrival {
        let before = self.now;
        self.now = Arrival {
            serial: before.serial + 1,
            by_gnome,
            is_put_back,
            may_be_unheard: false,
        };
        self.now.may_be_unheard = self.heard < before.serial && self.now.may_replace(before);
        self.now
    }

    /// Records the types `arrival` offered. Returns whether they mark it.
    pub(crate) fn offered(&mut self, arrival: Arrival, types: Vec<String>) -> bool {
        let is_marked = types.iter().any(|name| is_concealed(name));
        self.heard = self.heard.max(arrival.serial);
        match &mut self.secret {
            Some(secret) if secret.arrival.serial >= arrival.serial => {}
            Some(secret) if !is_marked => {
                secret.followed_by.get_or_insert(arrival.serial);
            }
            None if !is_marked => {}
            _ => {
                self.secret = Some(Secret {
                    arrival,
                    types,
                    hash: None,
                    followed_by: None,
                });
            }
        }
        is_marked
    }

    /// Records what the marked copy `arrival` holds. Nothing is not an answer: an app may refuse
    /// Shelf that way and still give GNOME the password.
    fn handed_over(&mut self, arrival: Arrival, content: &Hasher) {
        if let Some(secret) = &mut self.secret
            && secret.arrival == arrival
            && content.count() > 0
        {
            secret.hash = Some(content.finalize());
        }
    }

    /// Whether the unmarked copy `arrival` is what is left of a marked one. If it is not, the
    /// marked one is over: the same text copied later is a copy like any other. `hashes` are
    /// [`hash_of_start`] of its formats.
    pub(crate) fn judge(
        &mut self,
        arrival: Arrival,
        types: &[String],
        hashes: impl IntoIterator<Item = Hash>,
    ) -> Verdict {
        // One marked after `arrival` says nothing about it, and is still to come.
        let secret = self
            .secret
            .as_ref()
            .filter(|secret| secret.arrival.serial < arrival.serial);
        let known = secret.and_then(|secret| secret.hash);
        if hashes.into_iter().any(|hash| known == Some(hash)) {
            return Verdict::Secret;
        }
        if arrival.may_be_unheard && only_type(types).is_some() {
            return Verdict::CannotTell;
        }
        let Some(secret) = secret else {
            return Verdict::Ordinary;
        };
        if secret.may_have_become(arrival) && is_all_that_is_left(types, &secret.types) {
            return if known.is_none() && secret.arrival.serial == 0 {
                Verdict::CannotTell
            } else {
                Verdict::Secret
            };
        }
        self.secret = None;
        self.show();
        Verdict::Ordinary
    }
}

impl Secret {
    /// Whether `arrival` can be this copy after its app closed, going by where it came from.
    fn may_have_become(&self, arrival: Arrival) -> bool {
        // Of a Wayland app only the content can tell. The rest is for when that is not known.
        (arrival.is_put_back || (self.hash.is_none() && arrival.may_replace(self.arrival)))
            && self
                .followed_by
                .is_none_or(|serial| serial == arrival.serial)
    }
}

/// The type in `types` if there is one alone, as in what GNOME keeps of a closed app. Names without
/// a slash (`UTF8_STRING`) are X11's for text that is also listed under its MIME type.
fn only_type(types: &[String]) -> Option<&String> {
    let mut left = types.iter().filter(|name| name.contains('/'));
    left.next().filter(|_| left.next().is_none())
}

/// Whether `types` is what GNOME keeps of a closed app that `offered` these: one of them, alone.
fn is_all_that_is_left(types: &[String], offered: &[String]) -> bool {
    let is_text = |name: &String| is_plain_text(name);
    only_type(types)
        .is_some_and(|one| offered.contains(one) || (is_text(one) && offered.iter().any(is_text)))
}

/// The copy that is on the clipboard now, once the watching thread has seen every copy made before
/// this call.
pub(crate) fn latest() -> Arrival {
    let mut marks = marks();
    if let Some(server) = marks.server.clone() {
        marks.asked = marks.asked.wrapping_add(1);
        let asked = marks.asked;
        // The display server delivers this after everything that has happened so far.
        server.ask_to_catch_up(asked);
        marks = CAUGHT_UP
            .wait_timeout_while(marks, CATCH_UP, |marks| {
                marks.server.is_some() && marks.answered != asked
            })
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
    marks.now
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
    if marks.server.is_some() || set("WAYLAND_DISPLAY") || !set("DISPLAY") {
        return;
    }
    let Some((mut watcher, known)) = Watcher::start() else {
        return;
    };
    let server = Arc::clone(&watcher.server);
    let started = std::thread::Builder::new()
        .name("shelf-clipboard-marks".into())
        .spawn(move || {
            while watcher.step().is_some() {}
            *self::marks() = Marks::UNWATCHED;
            CAUGHT_UP.notify_all();
        });
    if started.is_ok() {
        *marks = known;
        marks.server = Some(server);
        marks.show();
    }
}

/// The connection the watching thread waits on. Any thread may send on it.
struct Server {
    x11: X11,
    window: u32,
    clipboard: u32,
    targets: u32,
    incr: u32,
    watcher: u32,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server").finish_non_exhaustive()
    }
}

impl Server {
    fn connect() -> Option<Self> {
        let x11 = X11::connect()?;
        let intern = |name| x11.intern(name);
        let (clipboard, targets) = (intern(b"CLIPBOARD")?, intern(b"TARGETS")?);
        let (incr, watcher) = (intern(b"INCR")?, intern(WATCHER)?);
        let window = x11.create_window(EventMask::NO_EVENT)?;
        x11.conn.xfixes_query_version(5, 0).ok()?.reply().ok()?;
        let every_change = SelectionEventMask::SET_SELECTION_OWNER
            | SelectionEventMask::SELECTION_WINDOW_DESTROY
            | SelectionEventMask::SELECTION_CLIENT_CLOSE;
        for selection in [clipboard, watcher] {
            x11.conn
                .xfixes_select_selection_input(window, selection, every_change)
                .ok()?
                .check()
                .ok()?;
        }
        Some(Self {
            x11,
            window,
            clipboard,
            targets,
            incr,
            watcher,
        })
    }

    fn owner(&self, selection: u32) -> Option<u32> {
        let reply = self.x11.conn.get_selection_owner(selection).ok()?.reply();
        reply
            .ok()
            .map(|r| r.owner)
            .filter(|&owner| owner != rune_x11::NONE)
    }

    /// Becomes the Shelf that shows what it knows.
    fn claim(&self) {
        let conn = &self.x11.conn;
        conn.set_selection_owner(self.window, self.watcher, rune_x11::CURRENT_TIME)
            .ok();
        conn.flush().ok();
    }

    fn show(&self, shown: &[u8]) {
        let conn = &self.x11.conn;
        let (property, kind) = (self.watcher, AtomEnum::STRING);
        conn.change_property8(PropMode::REPLACE, self.window, property, kind, shown)
            .ok();
        conn.flush().ok();
    }

    fn ask_to_catch_up(&self, asked: u32) {
        let conn = &self.x11.conn;
        let event = ClientMessageEvent::new(32, self.window, self.watcher, [asked, 0, 0, 0, 0]);
        conn.send_event(false, self.window, EventMask::NO_EVENT, event)
            .ok();
        conn.flush().ok();
    }
}

struct Watcher {
    server: Arc<Server>,
    question: Option<Question>,
    /// When the app that last copied closed, if nothing has been copied since.
    closed: Option<Instant>,
}

/// What is being asked about the latest copy. Each has a window of its own, so an answer that
/// comes after the next copy goes nowhere.
struct Question {
    window: u32,
    arrival: Arrival,
    /// What has come so far of content that arrives in pieces.
    pieces: Option<Hasher>,
}

impl Watcher {
    /// Connects, and learns what another Shelf knows about what is on the clipboard already.
    fn start() -> Option<(Self, Marks)> {
        let server = Server::connect()?;
        let mut key = [0; 32];
        File::open("/dev/urandom").ok()?.read_exact(&mut key).ok()?;
        let shown = server
            .owner(server.watcher)
            .and_then(|other| server.x11.property(false, other, server.watcher));
        if shown.is_none() {
            server.claim();
        }
        let mut marks = Marks::starting(key, shown.as_ref().map(|shown| shown.value.as_slice()));
        let mut watcher = Self {
            server: Arc::new(server),
            question: None,
            closed: None,
        };
        let owner = watcher.server.owner(watcher.server.clipboard);
        let by_gnome = owner.is_some_and(|owner| watcher.server.x11.is_window_manager(owner));
        let arrival = marks.arrived(by_gnome, false);
        if owner.is_some() {
            let window = watcher.ask()?;
            watcher.expect_answer(window, arrival);
        }
        Some((watcher, marks))
    }

    /// Asks what types were copied. An app that never answers holds nothing up.
    fn ask(&mut self) -> Option<u32> {
        let x11 = &self.server.x11;
        if let Some(old) = self.question.take() {
            x11.conn.destroy_window(old.window).ok()?.ignore_error();
        }
        let window = x11.create_window(EventMask::PROPERTY_CHANGE)?;
        self.convert(window, self.server.targets)?;
        Some(window)
    }

    fn expect_answer(&mut self, window: u32, arrival: Arrival) {
        self.question = Some(Question {
            window,
            arrival,
            pieces: None,
        });
    }

    fn convert(&self, window: u32, target: u32) -> Option<()> {
        let (server, now) = (&self.server, rune_x11::CURRENT_TIME);
        let conn = &server.x11.conn;
        conn.convert_selection(window, server.clipboard, target, server.clipboard, now)
            .ok()?
            .ignore_error();
        conn.flush().ok()
    }

    /// Waits for one event. `None` once the X server has gone.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(time): when an app closed, compared only with the next event"
    )]
    fn step(&mut self) -> Option<()> {
        let server = Arc::clone(&self.server);
        match server.x11.conn.wait_for_event() {
            Ok(Event::XfixesSelectionNotify(change)) if change.selection == server.watcher => {
                if change.owner == rune_x11::NONE {
                    server.claim();
                }
            }
            Ok(Event::XfixesSelectionNotify(change)) if change.owner == rune_x11::NONE => {
                self.closed = Some(Instant::now());
            }
            Ok(Event::XfixesSelectionNotify(change)) => {
                // First, because the app may be about to close.
                let window = self.ask()?;
                let by_gnome = server.x11.is_window_manager(change.owner);
                let closed = self.closed.take();
                let is_put_back =
                    by_gnome && closed.is_some_and(|at| at.elapsed() < PUT_BACK_WITHIN);
                let arrival = {
                    let mut marks = marks();
                    let arrival = marks.arrived(by_gnome, is_put_back);
                    marks.show();
                    arrival
                };
                self.expect_answer(window, arrival);
            }
            Ok(Event::SelectionNotify(answer)) if answer.property != rune_x11::NONE => {
                self.answered(answer.requestor, answer.target)?;
            }
            Ok(Event::PropertyNotify(change)) if change.state == Property::NEW_VALUE => {
                self.piece_arrived(change.window);
            }
            Ok(Event::ClientMessage(message)) => {
                marks().answered = message.data.as_data32()[0];
                CAUGHT_UP.notify_all();
            }
            Err(rune_x11::ConnectionError::ConnectionClosed) => return None,
            _ => {}
        }
        Some(())
    }

    fn answered(&mut self, window: u32, target: u32) -> Option<()> {
        let server = Arc::clone(&self.server);
        let Some(question) = self.question.as_mut().filter(|q| q.window == window) else {
            return Some(());
        };
        let Some(mut answer) = server.x11.property(true, window, server.clipboard) else {
            return Some(());
        };
        if target != server.targets {
            // Taking this away is what starts the pieces.
            let mut hasher = Hasher::new_keyed(&marks().key);
            if answer.type_ == server.incr {
                question.pieces = Some(hasher);
                return Some(());
            }
            add_start(&mut hasher, &answer.value);
            forget(&mut answer.value);
            hand_over(question.arrival, &hasher);
            return Some(());
        }
        let atoms: Vec<u32> = answer.value32().into_iter().flatten().collect();
        let types: Vec<String> = server.x11.names(&atoms);
        let kept = kept_type(&types).and_then(|name| server.x11.intern(name.as_bytes()));
        let is_marked = {
            let mut marks = marks();
            let is_marked = marks.offered(question.arrival, types);
            marks.show();
            is_marked
        };
        match kept {
            Some(kept) if is_marked => self.convert(window, kept),
            _ => Some(()),
        }
    }

    fn piece_arrived(&mut self, window: u32) {
        let Some(question) = self.question.as_mut().filter(|q| q.window == window) else {
            return;
        };
        let Some(pieces) = &mut question.pieces else {
            return;
        };
        let server = &self.server;
        let Some(mut piece) = server.x11.property(true, window, server.clipboard) else {
            return;
        };
        if piece.value.is_empty() {
            hand_over(question.arrival, pieces);
            question.pieces = None;
        } else {
            add_start(pieces, &piece.value);
            forget(&mut piece.value);
        }
    }
}

fn hand_over(arrival: Arrival, content: &Hasher) {
    let mut marks = marks();
    marks.handed_over(arrival, content);
    marks.show();
}

/// A hash that is the same for a text and for what GNOME keeps of it.
pub(crate) fn hash_of_start(key: &[u8; 32], content: &[u8]) -> Hash {
    let mut hasher = Hasher::new_keyed(key);
    add_start(&mut hasher, content);
    hasher.finalize()
}

/// Adds the next piece of some content to its [`hash_of_start`].
fn add_start(hasher: &mut Hasher, piece: &[u8]) {
    let added = usize::try_from(hasher.count()).unwrap_or(KEPT_TEXT_BYTES);
    let left = KEPT_TEXT_BYTES.saturating_sub(added);
    hasher.update(&piece[..piece.len().min(left)]);
}

/// Overwrites a password that is no longer needed.
fn forget(secret: &mut [u8]) {
    secret.fill(0);
    std::hint::black_box(secret);
}

#[cfg(test)]
impl Marks {
    /// What the watching thread does about a copy: `holder` made it, and it offers `types`, unless
    /// its app has gone before answering.
    pub(crate) fn copied(
        &mut self,
        holder: Holder,
        types: Option<Vec<String>>,
        content: Option<&[u8]>,
    ) {
        let arrival = self.arrived(holder != Holder::X11App, holder == Holder::GnomeAfterX11App);
        if types.is_some_and(|types| self.offered(arrival, types))
            && let Some(content) = content
        {
            let mut hasher = Hasher::new_keyed(&self.key);
            add_start(&mut hasher, content);
            self.handed_over(arrival, &hasher);
        }
    }
}

/// Who the X11 server says holds a copy.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Holder {
    X11App,
    /// For a Wayland app that is open, or for one that has closed.
    Gnome,
    GnomeAfterX11App,
}
