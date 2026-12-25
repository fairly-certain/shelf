//! Dedicated background worker thread for `shelf-desktop`.
//!
//! Owns `ShelfStore`, `IpcListener` (`shelf.sock`), and Zstd/WebP disk I/O so the UI thread never
//! blocks on SQLite queries, compression, syntax highlighting or thumbnail reads. Never calls
//! AppKit. Strictly joins on `Drop`.

use std::collections::VecDeque;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use rune::Waker;
use rune_highlights::Highlighter;
use shelf_cli::content::{NotReady, for_clipboard, plain_text_of};
use shelf_cli::files::sweep_exports;
use shelf_cli::ipc::{IpcListener, IpcThread, ShelfNotifyEvent};
use shelf_cli::ops::UNDO_TIME_MS;
use shelf_core::{AgentPolicy, Clock, Page, ParsedQuery};
use shelf_platform::{
    ClipboardRepresentation, ClipboardSnapshot, MissingReason, PasteInjectorBackend,
};
use shelf_protocol::{
    ClipItem, ContentHash, ContentKind, DeviceId, FetchState, ItemDetails, ItemId, ItemPresence,
};
use shelf_store::{
    IngestOptions, IngestOutcome, IngestSourceApp, RawRepresentation, SearchCursor, ShelfStore,
    SiteIcon, StoreConfig, StoreError, Unfinished, Wait, WallTime, copied_from, dots_of,
    ingest_clipboard_items,
};

use shelf_sync::{PairingRequest, SyncNodeConfig, pending_pairings};

use crate::away::Away;
use crate::model::{CardItem, CodeSpans, FilterTab, Row, card_width, highlight_code};
use crate::notice::UNDO_WINDOW_MS;
use crate::site_icons::{Answer, Ask, Net, SiteIcons};
use crate::sync_bridge::SyncBridge;
use crate::theme::{Faint, format_when, in_a_sentence};

/// How often the database is checked for outside changes when `shelf watch` owns the socket.
const WATCH_STORE_MS: u64 = 1_000;
/// Quiet time before old files are swept and SQLite is asked to give memory back.
const HOUSEKEEP_MS: u64 = 60_000;
/// Grace after the undo window, so a last-moment ⌘Z always wins.
const ERASE_GRACE_MS: u64 = 1_000;
/// How long to leave a site alone that has no icon or may not be asked, and one that did not answer.
const NO_ICON_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
const NO_ANSWER_MS: u64 = 60 * 60 * 1_000;
/// Settings key for whether websites are asked for their icons.
const SETTING_SITE_ICONS: &str = "show_site_icons";
/// How soon to try again when another program was using the history.
const RETRY_MS: u64 = 2_000;
/// Tries to write what still waits when Shelf quits. SQLite waits a few seconds at each.
const TRIES_AT_QUIT: usize = 4;
/// Copies held while another program has the history. The person is told of any more.
const MAX_WAITING_COPIES: usize = 32;
/// Who the audit log says decided a pairing.
const PAIRING_ACTOR: &str = "person";
/// Clips read from the store at a time when more than a page is wanted. Bounds memory.
const READ_CHUNK: usize = 500;
/// Maximum decompressed text bytes read for quick preview.
const MAX_PREVIEW_TEXT_BYTES: usize = 64 * 1024;
/// Maximum raw image bytes read for quick preview. Larger ones show their thumbnail.
const MAX_PREVIEW_IMAGE_BYTES: u64 = 8 * 1024 * 1024;

/// What the person is looking for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Search {
    pub(crate) text: String,
    pub(crate) filter: FilterTab,
}

impl Search {
    fn parse(&self, store: &ShelfStore, clock: &dyn Clock) -> Result<ParsedQuery, StoreError> {
        let mut parsed = store.parse_query(&self.text, clock)?;
        if self.filter == FilterTab::Saved {
            parsed.saved_only = true;
        } else if parsed.kind.is_none() {
            parsed.kind = self.filter.content_kind();
        }
        Ok(parsed)
    }
}

/// What a clip's content is wanted for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    Paste,
    Copy,
}

/// How a set of results relates to what is already on the strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reading {
    /// The first page of a new search.
    New,
    /// The same search read again because something changed.
    Again,
    /// Older clips to add at the end.
    More,
}

/// Something the UI wants to be woken for, also while the panel is hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Timer {
    /// Look again whether the app being pasted into has come forward.
    PasteCheck,
    /// The notice with this number has been up long enough.
    NoticeDone(u64),
    /// The cards on screen have been still since this many changes.
    LookedAt(u64),
    /// The shelf has been without the keyboard for a while. Each time it goes missing is counted.
    Keyboard(u64),
    /// Look again whether the shortcut has come up.
    KeysHeld,
}

/// Requests sent from the UI thread to the background [`ShelfWorker`].
#[derive(Debug)]
pub(crate) enum WorkerCommand {
    /// Says when everything sent before this has been done.
    #[cfg(test)]
    SayWhenDone(mpsc::Sender<()>),
    /// Read `count` clips of `search`, newest first, from the top or from where an earlier
    /// reading ended. Builds cards for those in `detail`, counted from the start of this reading.
    Query {
        generation: u64,
        search: Search,
        reading: Reading,
        from: Option<SearchCursor>,
        count: usize,
        detail: Range<usize>,
    },
    /// Build cards that were let go earlier, or may have changed.
    LoadCards { ids: Vec<ItemId> },
    /// Read thumbnails and app icons.
    LoadPictures {
        thumbs: Vec<ContentHash>,
        icons: Vec<ContentHash>,
    },
    /// Someone is looking at these clips. Find the icons of the sites they are from.
    WantSiteIcons { ids: Vec<ItemId> },
    /// A site answered.
    SiteAnswered { site: String, answer: Answer },
    /// Whether to show and ask for the icons of sites.
    ShowSiteIcons(bool),
    /// Work out the address that leads back to the page `id` was copied from.
    LoadPage { id: ItemId },
    /// Ingest a raw clipboard snapshot.
    IngestSnapshot(ClipboardSnapshot),
    /// Something was copied, and this is why it could not be read.
    CouldNotRead(String),
    /// Load everything needed to put `id` on the clipboard.
    LoadContent {
        id: ItemId,
        plain_only: bool,
        purpose: Purpose,
    },
    /// `id` was copied from the shelf, which makes it the most recent.
    Copied { id: ItemId },
    /// Send [`WorkerEvent::Due`] once `after_ms` have passed since `now_ms`.
    StartTimer {
        timer: Timer,
        now_ms: u64,
        after_ms: u64,
    },
    /// Toggle `is_saved` on `id`.
    ToggleSaved { id: ItemId, saved: bool },
    /// Hide `id` now and erase it once it can no longer be undone.
    DeleteItem { id: ItemId },
    /// Bring back a clip that has not been erased yet.
    RestoreItem { id: ItemId },
    /// Pull a large clip that is still on another device (progress via [`WorkerEvent::FetchUpdate`]).
    StartFetch { id: ItemId },
    /// Stop pulling `id`.
    CancelFetch { id: ItemId },
    /// Answer a device asking to be paired.
    AnswerPairing { endpoint_id: String, allow: bool },
    /// Load bounded text or image bytes for the quick preview.
    LoadFullPreview { id: ItemId },
    /// Persist updated [`AgentPolicy`] into `settings`.
    UpdateAgentPolicy(AgentPolicy),
    /// Read what Settings shows.
    RefreshStatus,
    /// Release SQLite scratch pages (`PRAGMA shrink_memory` + passive WAL checkpoint).
    TrimMemory,
    /// What [`crate::timings`] has to say, for its file.
    SaveTimings(String),
    /// Another program wrote to `shelf.sock`.
    FromSocket(ShelfNotifyEvent),
    /// GNOME's overview keeps the keyboard from every window.
    #[cfg(target_os = "linux")]
    LeaveOverview,
    /// Gracefully exit the worker loop.
    Shutdown,
}

/// A device clips are shared with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Peer {
    pub(crate) name: String,
    /// What a person has to do before sharing works again.
    pub(crate) trouble: Option<String>,
}

/// Why a copy is missing from the history, or part of it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotKept {
    TooLarge,
    /// The app it was copied from did not hand it over in time.
    TooSlow {
        app: Option<String>,
    },
    Denied,
    /// The app offered it and then gave nothing.
    Nothing {
        app: Option<String>,
    },
    DiskFull,
    Busy,
    Other(String),
}

/// A clip's content, or why there is none. A preview or label is never offered as content.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Content {
    /// Each inner list is one pasteboard item, in the order it was copied.
    Ready(Vec<Vec<ClipboardRepresentation>>),
    /// Some of it is not on this device.
    NotHere,
    NoPlainText,
    /// The clip was erased.
    Gone,
}

/// An encoded icon, and the cards it is hard to make out on.
pub(crate) type Icon = (Arc<[u8]>, Faint);

/// Responses pushed from [`ShelfWorker`] back to the UI thread.
#[derive(Debug)]
pub(crate) enum WorkerEvent {
    Results {
        generation: u64,
        reading: Reading,
        rows: Vec<Row>,
        /// Where the next page starts. `None` when the oldest matching clip is included.
        next: Option<SearchCursor>,
        /// How many clips there are, when it was worth counting.
        total: Option<u64>,
    },
    Cards {
        cards: Vec<CardItem>,
        /// Asked for and no longer in the history.
        gone: Vec<ItemId>,
    },
    /// Encoded pictures. `None` means the store does not have it.
    Pictures {
        thumbs: Vec<(ContentHash, Option<Arc<[u8]>>)>,
        icons: Vec<(ContentHash, Option<Icon>)>,
    },
    /// A site's icon has arrived.
    SiteIcon {
        site: String,
        icon: ContentHash,
    },
    /// Where [`WorkerCommand::LoadPage`] leads.
    Page {
        address: String,
    },
    /// Clips changed for a reason other than a command from the UI.
    StoreMutated,
    /// Something was copied that Shelf could not keep, or not all of it.
    NotKept(NotKept),
    /// A star, a delete or an undo did not make it into the history, and why.
    NotSaved(String),
    /// A clip to star or bring back is no longer there.
    Gone(ItemId),
    /// A reading failed, and is tried again in a moment.
    CannotRead(String),

    /// Signals the UI to toggle shelf visibility (received via `shelf toggle` over `shelf.sock`),
    /// optionally carrying a Wayland/X11 activation token for compositor-authorized focus.
    ToggleRequested {
        activation_token: Option<String>,
        /// When a key ran the command, in milliseconds since the machine started.
        pressed_at_ms: Option<u64>,
    },
    /// How long a held key waits before it repeats, and how often it does then.
    #[cfg(target_os = "linux")]
    KeyRepeat((u64, u64)),
    Content {
        id: ItemId,
        plain_only: bool,
        purpose: Purpose,
        content: Content,
    },
    Due(Timer),
    /// Bounded decoded text for quick preview, with syntax colours for code.
    FullTextPreviewLoaded {
        id: ItemId,
        text: String,
        code: Option<CodeSpans>,
    },
    /// Decodable image bytes (full PNG/JPEG/WebP or fallback thumb) for quick preview.
    FullImagePreviewLoaded {
        id: ItemId,
        bytes: Arc<[u8]>,
    },
    /// Status and policy snapshot for Settings.
    StatusUpdated {
        agent_policy: AgentPolicy,
        accessibility_granted: bool,
        login_item_enabled: bool,
        peers: Vec<Peer>,
        sync_active: bool,
        show_site_icons: bool,
        pairing: Vec<PairingRequest>,
    },
    /// Progress or outcome of pulling a large clip from another device.
    FetchUpdate {
        id: ItemId,
        state: FetchState,
    },
    /// Fatal worker initialisation error surfaced clearly in the UI.
    FatalError(String),
}

/// Owned handle to Shelf's single background worker thread.
pub(crate) struct ShelfWorker {
    tx: Sender<WorkerCommand>,
    rx: Receiver<WorkerEvent>,
    waker: Arc<Mutex<Option<Waker>>>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for ShelfWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShelfWorker")
            .field("running", &self.thread.is_some())
            .finish_non_exhaustive()
    }
}

impl ShelfWorker {
    /// Spawns the named background worker owning `ShelfStore` and `shelf.sock`.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(spawn): ShelfWorker owns and cleanly joins its single background thread on Drop"
    )]
    pub(crate) fn spawn(
        data_dir: PathBuf,
        device_id: DeviceId,
        clock: Arc<dyn Clock>,
        net: Net,
    ) -> std::io::Result<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCommand>();
        let (ev_tx, ev_rx) = mpsc::channel::<WorkerEvent>();
        let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
        let waker_bg = Arc::clone(&waker);
        let inbox = cmd_tx.clone();

        let handle = std::thread::Builder::new()
            .name("shelf-worker".into())
            .spawn(move || {
                let outbox = Outbox {
                    tx: ev_tx,
                    waker: waker_bg,
                };
                if let Some(mut worker) =
                    Worker::open(data_dir, device_id, clock, outbox, inbox, net)
                {
                    worker.run(&cmd_rx);
                }
            })?;

        Ok(Self {
            tx: cmd_tx,
            rx: ev_rx,
            waker,
            thread: Some(handle),
        })
    }

    /// Registers the Rune UI [`Waker`] so worker responses immediately wake the frame loop.
    pub(crate) fn set_waker(&self, waker: Waker) {
        let mut slot = self
            .waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(waker);
    }

    /// Sends a command to the background worker (non-blocking).
    pub(crate) fn send(&self, cmd: WorkerCommand) {
        drop(self.tx.send(cmd));
    }

    /// A way for the capture thread to hand over what was copied.
    pub(crate) fn sender(&self) -> impl Fn(WorkerCommand) + Send + 'static {
        let tx = self.tx.clone();
        move |cmd| drop(tx.send(cmd))
    }

    /// Drains all ready worker events without blocking the UI thread.
    pub(crate) fn drain_events(&self) -> Vec<WorkerEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }

    /// Stops and joins the background thread cleanly.
    pub(crate) fn shutdown(&mut self) {
        drop(self.tx.send(WorkerCommand::Shutdown));
        if let Some(handle) = self.thread.take() {
            drop(handle.join());
        }
    }
}

impl Drop for ShelfWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The way back to the UI thread. Cloned into the sync thread's callbacks.
#[derive(Clone)]
struct Outbox {
    tx: Sender<WorkerEvent>,
    waker: Arc<Mutex<Option<Waker>>>,
}

impl Outbox {
    fn send(&self, ev: WorkerEvent) {
        if self.tx.send(ev).is_err() {
            return;
        }
        let slot = self
            .waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(wake) = slot.as_ref() {
            wake();
        }
    }
}

/// Whether Shelf is started at login. On Linux a systemd unit does that, so that there is only ever
/// one Shelf.
fn starts_at_login() -> bool {
    #[cfg(target_os = "linux")]
    return shelf_platform::linux::app::starts_at_login();
    #[cfg(not(target_os = "linux"))]
    matches!(
        rune::login_item::status(),
        rune::login_item::LoginItemStatus::Enabled
    )
}

#[cfg(target_os = "macos")]
fn check_accessibility() -> bool {
    shelf_platform::MacPasteInjector.has_accessibility_permission()
}

#[cfg(target_os = "linux")]
fn check_accessibility() -> bool {
    shelf_platform::LinuxPasteInjector.has_accessibility_permission()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn check_accessibility() -> bool {
    false
}

/// Something the person did that the history has yet to take in.
enum Write {
    Keep(Box<Copied>),
    Used(ItemId),
    Star { id: ItemId, saved: bool },
    Hide(ItemId),
    Restore(ItemId),
}

/// A copy as it was read from the clipboard.
struct Copied {
    items: Vec<Vec<RawRepresentation>>,
    source_app: Option<IngestSourceApp>,
    /// What is missing from it.
    lost: Option<NotKept>,
}

/// Everything the worker thread owns.
struct Worker {
    store: ShelfStore,
    data_dir: PathBuf,
    device_id: DeviceId,
    clock: Arc<dyn Clock>,
    out: Outbox,
    /// Hands socket events to the inbox. `None` when `shelf watch` owns the socket.
    socket: Option<IpcThread>,
    sync: Option<SyncBridge>,
    site_icons: SiteIcons,
    show_site_icons: bool,
    highlighter: Highlighter,
    /// When each is due and how long that was from when it was set.
    timers: Vec<(u64, u64, Timer)>,
    /// What waits for another program to let go of the history, in the order it was done.
    unwritten: VecDeque<Write>,
    /// When to try those again.
    write_at: Option<u64>,
    /// Readings that failed since the last search, and when to try them again.
    unread: Vec<(u64, WorkerCommand)>,
    /// The clips hidden in this app, and when. Others were deleted elsewhere, where undo lasts longer.
    hidden_here: Vec<(u64, ItemId)>,
    /// When each of those stops being recoverable, or to try again what could not be erased.
    erase_at: Vec<u64>,
    next_store_check: u64,
    housekeep_at: Option<u64>,
    last_counts: Option<(u64, u64)>,
}

impl Worker {
    fn open(
        data_dir: PathBuf,
        device_id: DeviceId,
        clock: Arc<dyn Clock>,
        out: Outbox,
        inbox: Sender<WorkerCommand>,
        net: Net,
    ) -> Option<Self> {
        let store = match ShelfStore::open(&StoreConfig::new(data_dir.clone()), device_id.clone()) {
            Ok(store) => store,
            Err(err) => {
                out.send(WorkerEvent::FatalError(format!(
                    "Shelf could not open its history: {err}"
                )));
                return None;
            }
        };
        let answers = inbox.clone();
        let site_icons = SiteIcons::new(net, move |site, answer| {
            drop(answers.send(WorkerCommand::SiteAnswered { site, answer }));
        });
        let to_inbox = move |event| drop(inbox.send(WorkerCommand::FromSocket(event)));
        let socket = match IpcListener::bind(&data_dir).and_then(|l| l.spawn(to_inbox)) {
            Ok(thread) => Some(thread),
            Err(err) => {
                eprintln!(
                    "shelf-desktop: IPC socket already owned ({err}); falling back to DB watch"
                );
                None
            }
        };
        let mut worker = Self {
            last_counts: counts(&store),
            show_site_icons: match store.get_setting(SETTING_SITE_ICONS) {
                Ok(chosen) => chosen.unwrap_or(true),
                // It may say no.
                Err(err) => {
                    eprintln!("shelf-desktop: could not read a setting, so no icons ({err})");
                    false
                }
            },
            site_icons,
            store,
            data_dir,
            device_id,
            clock,
            out,
            socket,
            sync: None,
            highlighter: Highlighter::new(),
            timers: Vec::new(),
            unwritten: VecDeque::new(),
            write_at: None,
            unread: Vec::new(),
            hidden_here: Vec::new(),
            erase_at: Vec::new(),
            next_store_check: 0,
            housekeep_at: None,
        };
        // What was deleted before the app last quit, once that is long enough ago.
        worker.erase_hidden();
        worker.reconcile_sync();
        worker.emit_status();
        worker.read_key_repeat();
        Some(worker)
    }

    fn run(&mut self, inbox: &Receiver<WorkerCommand>) {
        let mut waiting: VecDeque<WorkerCommand> = VecDeque::new();
        loop {
            if waiting.is_empty() {
                match self.wait(inbox) {
                    Ok(cmd) => waiting.push_back(cmd),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            waiting.extend(inbox.try_iter());
            if let Some(cmd) = waiting.pop_front() {
                if matches!(cmd, WorkerCommand::Shutdown) {
                    break;
                }
                self.housekeep_at = Some(self.clock.now_unix_ms().saturating_add(HOUSEKEEP_MS));
                if !is_overtaken(&cmd, &waiting) {
                    self.handle(cmd);
                }
            }
            // An undo is sent before its time is up, and an erase falls due only after that. So with
            // the clock read first, any undo still in time is in the inbox by now, and goes first.
            let now = self.clock.now_unix_ms();
            waiting.extend(inbox.try_iter());
            let is_undo = |cmd: &WorkerCommand| matches!(cmd, WorkerCommand::RestoreItem { .. });
            if !waiting.iter().any(is_undo) {
                self.do_what_is_due(now);
            }
        }
        for _ in 0..TRIES_AT_QUIT {
            if !self.unwritten.is_empty() {
                self.write_waiting();
            }
        }
        if !self.unwritten.is_empty() {
            let lost = self.unwritten.len();
            eprintln!("shelf-desktop: the history was busy, so the last {lost} changes are lost");
        }
        if let Some(mut sync) = self.sync.take() {
            sync.shutdown();
        }
        self.site_icons.stop();
        drop(self.store.trim_memory());
    }

    /// Sleeps until a command arrives or something is due. With nothing due, that is for good.
    fn wait(&self, inbox: &Receiver<WorkerCommand>) -> Result<WorkerCommand, RecvTimeoutError> {
        let Some(at) = self.next_deadline() else {
            return inbox.recv().map_err(|_| RecvTimeoutError::Disconnected);
        };
        let now = self.clock.now_unix_ms();
        inbox.recv_timeout(Duration::from_millis(at.saturating_sub(now)))
    }

    fn next_deadline(&self) -> Option<u64> {
        let watch = self.socket.is_none().then_some(self.next_store_check);
        self.timers
            .iter()
            .map(|(at, ..)| *at)
            .chain(self.erase_at.iter().copied())
            .chain(self.housekeep_at)
            .chain(self.write_at)
            .chain(self.unread.iter().map(|(at, _)| *at))
            .chain(watch)
            .min()
    }

    fn do_what_is_due(&mut self, now: u64) {
        let mut due = Vec::new();
        self.timers.retain(|(at, after_ms, timer)| {
            // The clock can be set back, which must not leave the shelf waiting for an hour.
            let is_due = *at <= now || *at - now > *after_ms;
            if is_due {
                due.push(*timer);
            }
            !is_due
        });
        for timer in due {
            self.out.send(WorkerEvent::Due(timer));
        }

        let unread = std::mem::take(&mut self.unread);
        let (again, later) = unread.into_iter().partition(|(at, _)| *at <= now);
        self.unread = later;
        for (_, reading) in again {
            self.handle(reading);
        }

        // Before erasing, because a delete may have been taken back in the meantime.
        if self.write_at.is_some_and(|at| at <= now) {
            self.write_waiting();
        }

        let waiting = self.erase_at.len();
        self.erase_at.retain(|at| *at > now);
        if self.erase_at.len() < waiting {
            self.erase_hidden();
        }

        if self.housekeep_at.is_some_and(|at| at <= now) {
            self.housekeep_at = None;
            self.erase_hidden();
            sweep_exports(&self.store, &self.data_dir, now);
            drop(self.store.trim_memory());
        }

        if self.socket.is_none() && self.next_store_check <= now {
            self.next_store_check = now + WATCH_STORE_MS;
            let seen = counts(&self.store);
            if seen.is_some() && seen != self.last_counts {
                self.last_counts = seen;
                self.out.send(WorkerEvent::StoreMutated);
            }
        }
    }

    fn on_socket_event(&mut self, ev: ShelfNotifyEvent) {
        match ev {
            ShelfNotifyEvent::ToggleShelf {
                activation_token,
                pressed_at_ms,
            } => {
                self.out.send(WorkerEvent::ToggleRequested {
                    activation_token,
                    pressed_at_ms,
                });
                return;
            }
            ShelfNotifyEvent::SyncUpdated => {
                self.reconcile_sync();
                self.emit_status();
            }
            _ => {}
        }
        self.out.send(WorkerEvent::StoreMutated);
    }

    fn handle(&mut self, cmd: WorkerCommand) {
        match cmd {
            WorkerCommand::Query {
                generation,
                search,
                reading,
                from,
                count,
                detail,
            } => {
                // Nothing asked before this is wanted any more.
                self.unread.clear();
                let (rows, next) = match self.read(&search, from, count, &detail) {
                    Ok(read) => read,
                    Err(err) => {
                        self.out.send(WorkerEvent::CannotRead(err.to_string()));
                        return self.read_later(WorkerCommand::Query {
                            generation,
                            search,
                            reading,
                            from,
                            count,
                            detail,
                        });
                    }
                };
                // Only an empty search box shows the number.
                let total = (search.text.is_empty() && reading != Reading::More)
                    .then(|| self.store.count_items(None).ok())
                    .flatten();
                self.out.send(WorkerEvent::Results {
                    generation,
                    reading,
                    rows,
                    next,
                    total,
                });
            }
            WorkerCommand::LoadCards { ids } => {
                let mut cards = Vec::with_capacity(ids.len());
                let (mut gone, mut unread) = (Vec::new(), Vec::new());
                for id in ids {
                    match self.store.get_item(id) {
                        Ok(Some(item)) if item.deleted_at_ms.is_none() => {
                            cards.push(self.card(&item));
                        }
                        Ok(_) => gone.push(id),
                        Err(_) => unread.push(id),
                    }
                }
                if !unread.is_empty() {
                    self.read_later(WorkerCommand::LoadCards { ids: unread });
                }
                self.out.send(WorkerEvent::Cards { cards, gone });
            }
            WorkerCommand::LoadPictures { thumbs, icons } => {
                let read = |h| self.store.blobs().get_thumb(h).ok().flatten();
                let icon = |h| {
                    let bytes = read(h)?;
                    let faint = Faint::of(&dots_of(&bytes).unwrap_or_default());
                    Some((Arc::from(bytes), faint))
                };
                self.out.send(WorkerEvent::Pictures {
                    thumbs: thumbs
                        .into_iter()
                        .map(|h| (h, read(h).map(Arc::from)))
                        .collect(),
                    icons: icons.into_iter().map(|h| (h, icon(h))).collect(),
                });
            }
            WorkerCommand::WantSiteIcons { ids } => {
                for id in ids {
                    let item = self.store.get_item(id).ok().flatten();
                    if let Some(page) =
                        item.and_then(|item| Page::parse(item.source_url.as_deref()?))
                    {
                        self.want_site_icon(page, false);
                    }
                }
            }
            WorkerCommand::SiteAnswered { site, answer } => self.on_site_answer(site, answer),
            WorkerCommand::ShowSiteIcons(show) => {
                if !show {
                    self.site_icons.stop();
                }
                match self.store.set_setting(SETTING_SITE_ICONS, &show) {
                    Ok(()) => self.show_site_icons = show,
                    Err(err) => {
                        eprintln!("shelf-desktop: could not keep a setting ({err})");
                        // The switch goes back to what is so.
                        self.emit_status();
                    }
                }
            }
            WorkerCommand::LoadPage { id } => {
                if let Some(address) = self.way_back(id) {
                    self.out.send(WorkerEvent::Page { address });
                }
            }
            WorkerCommand::IngestSnapshot(snap) => self.ingest(snap),
            WorkerCommand::CouldNotRead(why) => {
                self.out.send(WorkerEvent::NotKept(NotKept::Other(why)));
            }
            WorkerCommand::LoadContent {
                id,
                plain_only,
                purpose,
            } => {
                let content = self.load_content(id, plain_only);
                self.out.send(WorkerEvent::Content {
                    id,
                    plain_only,
                    purpose,
                    content,
                });
            }
            WorkerCommand::Copied { id } => self.write(Write::Used(id)),
            WorkerCommand::StartTimer {
                timer,
                now_ms,
                after_ms,
            } => {
                let at = now_ms.saturating_add(after_ms);
                self.timers.push((at, after_ms, timer));
            }
            WorkerCommand::ToggleSaved { id, saved } => self.write(Write::Star { id, saved }),
            WorkerCommand::DeleteItem { id } => self.write(Write::Hide(id)),
            WorkerCommand::RestoreItem { id } => self.write(Write::Restore(id)),
            WorkerCommand::StartFetch { id } => match &self.sync {
                Some(sync) => sync.start_fetch(id),
                None => self.out.send(WorkerEvent::FetchUpdate {
                    id,
                    state: FetchState::Offline,
                }),
            },
            WorkerCommand::CancelFetch { id } => {
                if let Some(sync) = &self.sync {
                    sync.cancel_fetch(id);
                }
            }
            WorkerCommand::AnswerPairing { endpoint_id, allow } => {
                self.answer_pairing(&endpoint_id, allow);
                self.reconcile_sync();
                self.emit_status();
            }
            WorkerCommand::LoadFullPreview { id } => self.load_preview(id),
            WorkerCommand::UpdateAgentPolicy(policy) => {
                drop(self.store.save_agent_policy(&policy));
                self.emit_status();
            }
            #[cfg(test)]
            WorkerCommand::SayWhenDone(done) => drop(done.send(())),
            WorkerCommand::RefreshStatus => {
                self.reconcile_sync();
                self.emit_status();
                self.read_key_repeat();
            }
            WorkerCommand::TrimMemory => drop(self.store.trim_memory()),
            WorkerCommand::SaveTimings(text) => {
                let file = self.data_dir.join(crate::timings::TIMINGS_FILE);
                drop(shelf_store::durable::write_atomic(&file, text.as_bytes()));
            }
            WorkerCommand::FromSocket(event) => self.on_socket_event(event),
            #[cfg(target_os = "linux")]
            WorkerCommand::LeaveOverview => shelf_platform::linux::app::leave_overview(),
            WorkerCommand::Shutdown => {}
        }
    }

    /// Tries a reading again in a moment. The UI waits for its answer, however late.
    fn read_later(&mut self, reading: WorkerCommand) {
        let at = self.clock.now_unix_ms().saturating_add(RETRY_MS);
        self.unread.push((at, reading));
    }

    /// Reads in chunks, so asking for all of history never holds all of it at once.
    fn read(
        &mut self,
        search: &Search,
        from: Option<SearchCursor>,
        count: usize,
        detail: &Range<usize>,
    ) -> Result<(Vec<Row>, Option<SearchCursor>), StoreError> {
        let parsed = search.parse(&self.store, self.clock.as_ref())?;
        let mut rows = Vec::new();
        let mut next = from;
        loop {
            let want = READ_CHUNK.min(count.saturating_sub(rows.len()));
            let page = match next {
                Some(cursor) => self.store.search_after(&parsed, want, cursor),
                None => self.store.search(&parsed, want, 0),
            }?;
            for item in &page.items {
                let wanted = detail.contains(&rows.len());
                rows.push(Row {
                    id: item.id,
                    recency_ms: item.updated_at_ms,
                    width: card_width(item),
                    card: wanted.then(|| Box::new(self.card(item))),
                });
            }
            next = page.next;
            if next.is_none() || rows.len() >= count {
                self.highlighter.shrink_idle();
                return Ok((rows, next));
            }
        }
    }

    /// Changes the history now, or as soon as another program lets go of it. Nothing overtakes what
    /// was done before it.
    fn write(&mut self, write: Write) {
        self.unwritten.push_back(write);
        if self.write_at.is_none() {
            self.write_waiting();
        }
    }

    fn write_waiting(&mut self) {
        let was_late = self.write_at.take().is_some();
        while let Some(write) = self.unwritten.pop_front() {
            match self.try_write(&write) {
                Ok(()) => {}
                // SQLite has already waited a few seconds.
                Err(StoreError::Busy) => {
                    self.unwritten.push_front(write);
                    self.write_at = Some(self.clock.now_unix_ms().saturating_add(RETRY_MS));
                    return;
                }
                Err(err) => self.out.send(match (write, err) {
                    (Write::Keep(_), StoreError::DiskFull) => {
                        WorkerEvent::NotKept(NotKept::DiskFull)
                    }
                    (Write::Keep(_), err) => WorkerEvent::NotKept(NotKept::Other(err.to_string())),
                    (_, err) => WorkerEvent::NotSaved(err.to_string()),
                }),
            }
        }
        if was_late {
            self.out.send(WorkerEvent::StoreMutated);
        }
    }

    fn try_write(&mut self, write: &Write) -> Result<(), StoreError> {
        let clock = Arc::clone(&self.clock);
        match write {
            Write::Keep(copied) => self.keep(copied)?,
            Write::Used(id) => {
                if self.store.mark_used(*id, clock.as_ref())? {
                    self.sync_soon();
                }
            }
            Write::Star { id, saved } => {
                if self.store.set_saved(*id, *saved, clock.as_ref())? {
                    self.sync_soon();
                } else {
                    self.out.send(WorkerEvent::Gone(*id));
                }
            }
            // A clip that is gone already is what the person wanted.
            Write::Hide(id) => {
                if self.store.hide_item(*id, clock.as_ref())? {
                    let now = clock.now_unix_ms();
                    self.hidden_here.push((now, *id));
                    self.erase_at.push(now + UNDO_WINDOW_MS + ERASE_GRACE_MS);
                }
            }
            Write::Restore(id) => {
                // Nothing to do is fine for a clip that never went, but not for one that is gone.
                if !self.store.restore_item(*id)? && self.store.get_item(*id)?.is_none() {
                    self.out.send(WorkerEvent::Gone(*id));
                }
            }
        }
        Ok(())
    }

    /// Erases every deleted clip whose undo time is over.
    fn erase_hidden(&mut self) {
        if let Some(at) = self.write_at {
            self.erase_at.push(at);
            return;
        }
        let clock = self.clock.as_ref();
        let ago = |ms| clock.now_unix_ms().saturating_sub(ms);
        let own = ago(UNDO_WINDOW_MS + ERASE_GRACE_MS);
        let is_due = |hidden: &&(u64, ItemId)| hidden.0 <= own;
        let due = self.hidden_here.iter().filter(is_due);
        let due: Vec<ItemId> = due.map(|hidden| hidden.1).collect();
        let reports = self
            .store
            .erase_hidden_of(&due, own, clock)
            .and_then(|own| {
                let others = self
                    .store
                    .erase_hidden_older_than(ago(UNDO_TIME_MS), clock)?;
                Ok((own, others))
            });
        let (erased, unfinished) = match reports {
            Ok((own, others)) => (own.erased + others.erased, others.unfinished),
            Err(err) => {
                eprintln!("shelf-desktop: could not erase deleted clips ({err})");
                return;
            }
        };
        self.hidden_here.retain(|hidden| hidden.0 > own);
        if let Ok(Some(oldest)) = self.store.oldest_hidden_ms() {
            let at = oldest.saturating_add(UNDO_TIME_MS);
            if !self.erase_at.contains(&at) {
                self.erase_at.push(at);
            }
        }
        if erased > 0 {
            self.sync_soon();
        }
        if let Some(unfinished) = unfinished {
            // Traces stay queued in the store, so keep asking until they are gone.
            let wait = match unfinished {
                Unfinished::InUse => RETRY_MS,
                Unfinished::Failed(reason) => {
                    eprintln!("shelf-desktop: could not finish erasing ({reason})");
                    HOUSEKEEP_MS
                }
            };
            let again = self.clock.now_unix_ms().saturating_add(wait);
            if self.erase_at.iter().all(|at| *at > again) {
                self.erase_at.push(again);
            }
        }
    }

    fn card(&mut self, item: &ClipItem) -> CardItem {
        let away = match self.store.item_presence(item) {
            ItemPresence::Here => None,
            ItemPresence::Remote { missing_bytes } => Some(Away {
                device: self.device_name(&item.origin_device),
                missing_bytes,
            }),
        };
        let mut card = CardItem::from_clip(item, away, &mut self.highlighter);
        if let Some(page) = &mut card.page
            && let Ok(SiteIcon::Here(icon)) = self.store.site_icon(&page.site)
        {
            page.icon = Some(icon);
        }
        let read = |unix_ms| self.store.local_time(unix_ms).ok();
        if let (Some(first), Some(last), Some(now)) = (
            read(item.created_at_ms),
            read(item.updated_at_ms),
            read(self.clock.now_unix_ms()),
        ) {
            card.copied = copied(first, last, now);
        }
        card.machine = self.machine(item);
        card
    }

    /// The device a clip was copied on, once there is more than one it could be.
    fn machine(&self, item: &ClipItem) -> Option<String> {
        const HERE: &str = if cfg!(target_os = "macos") {
            "this Mac"
        } else {
            "this computer"
        };
        let there = self.device_name(&item.origin_device);
        if self.store.is_received(item.id).unwrap_or(false) {
            return Some(there.unwrap_or_else(|| "another computer".to_owned()));
        }
        there.map(|_| HERE.to_owned())
    }

    /// Asks a site for its icon unless it is held, was not to be had a while ago, or nobody wants it.
    fn want_site_icon(&mut self, page: Page, was_just_there: bool) {
        if !self.show_site_icons {
            return;
        }
        let is_due = match self.store.site_icon(page.site()) {
            Ok(SiteIcon::Unknown) => true,
            Ok(SiteIcon::NotUntil(wait)) => {
                wait.until_ms <= self.clock.now_unix_ms() || (was_just_there && wait.is_private)
            }
            Ok(SiteIcon::Here(_)) | Err(_) => false,
        };
        if is_due {
            self.site_icons.ask(Ask {
                page,
                was_just_there,
            });
        }
    }

    fn on_site_answer(&mut self, site: String, answer: Answer) {
        if !self.site_icons.answered(&site) {
            return;
        }
        let wait = |for_ms| Wait {
            until_ms: self.clock.now_unix_ms().saturating_add(for_ms),
            is_private: answer == Answer::Private,
        };
        let icon = match answer {
            Answer::Nothing | Answer::Private => Err(wait(NO_ICON_MS)),
            Answer::Unreachable => Err(wait(NO_ANSWER_MS)),
            Answer::Icon(picture) => Ok(picture),
        };
        if let Ok(Some(icon)) = self.store.save_site_icon(&site, icon) {
            self.out.send(WorkerEvent::SiteIcon { site, icon });
        }
    }

    /// The address of the page `id` was copied from, leading to the copied words where it has any.
    fn way_back(&self, id: ItemId) -> Option<String> {
        let item = self.store.get_item(id).ok()??;
        let page = Page::parse(item.source_url.as_deref()?)?;
        let is_words = matches!(item.kind, ContentKind::Text | ContentKind::Code);
        let words = plain_text_of(&item.representations)
            .filter(|_| is_words)
            .and_then(|rep| {
                let bytes = self.store.content(id, rep.blob_hash).ok().flatten()?;
                Some(shelf_store::ingest::decode_text(&rep.uti, &bytes))
            });
        Some(page.link(words.as_deref()))
    }

    /// What the person called the device `id` was derived from. With one paired device there is
    /// nowhere else a clip could be.
    fn device_name(&self, id: &DeviceId) -> Option<String> {
        let peers = self.store.list_sync_peers(false).ok()?;
        let key = id.as_str().rsplit(':').next().unwrap_or_default();
        peers
            .iter()
            .find(|p| !key.is_empty() && p.endpoint_id.starts_with(key))
            .or_else(|| peers.first())
            .map(|p| p.name.clone())
    }

    /// The person answered a device asking to be paired.
    fn answer_pairing(&self, endpoint_id: &str, allow: bool) {
        let clock = self.clock.as_ref();
        let answered = if allow {
            self.store.approve_peer(endpoint_id, PAIRING_ACTOR, clock)
        } else {
            self.store.reject_peer(endpoint_id, PAIRING_ACTOR, clock)
        };
        if let Err(err) = answered {
            eprintln!("shelf-desktop: could not record the pairing answer ({err})");
        }
    }

    fn ingest(&mut self, snap: ClipboardSnapshot) {
        if snap.is_internal || snap.is_concealed {
            return;
        }
        let app = snap.source_app.as_ref().map(|a| a.name.clone());
        // Formats that are normally empty are not worth a word. These three lose something.
        let lost = snap.missing.iter().find_map(|m| match m.reason {
            MissingReason::TooLarge { .. } => Some(NotKept::TooLarge),
            MissingReason::TimedOut => Some(NotKept::TooSlow { app: app.clone() }),
            MissingReason::Denied => Some(NotKept::Denied),
            MissingReason::NotProvided => None,
        });
        let mut items: Vec<Vec<RawRepresentation>> = snap
            .items
            .into_iter()
            .map(|item| {
                item.into_iter()
                    .map(|rep| RawRepresentation {
                        uti: rep.uti,
                        bytes: rep.bytes,
                    })
                    .collect()
            })
            .collect();
        // The store records an offered format without bytes as unreadable.
        for missing in snap.missing {
            if let Some(item) = items.get_mut(missing.item_index) {
                item.push(RawRepresentation {
                    uti: missing.uti,
                    bytes: Vec::new(),
                });
            }
        }
        let source_app = snap.source_app.map(|a| IngestSourceApp {
            bundle_id: a.bundle_id,
            name: a.name,
            accent_argb: None,
            icon_png: a.icon_png,
        });
        let copied = Copied {
            items,
            source_app,
            lost,
        };
        let is_copy = |write: &&Write| matches!(write, Write::Keep(_));
        if self.unwritten.iter().filter(is_copy).count() < MAX_WAITING_COPIES {
            self.write(Write::Keep(Box::new(copied)));
        } else {
            self.out.send(WorkerEvent::NotKept(NotKept::Busy));
        }
    }

    fn keep(&mut self, copied: &Copied) -> Result<(), StoreError> {
        // Without it, a copy from an app the person told Shelf to ignore would be stored.
        let privacy = self.store.load_privacy_policy()?;
        let outcome = ingest_clipboard_items(
            &mut self.store,
            &copied.items,
            copied.source_app.as_ref(),
            &privacy,
            &self.device_id,
            self.clock.as_ref(),
            &IngestOptions::default(),
        )?;
        let trouble = match outcome {
            IngestOutcome::Stored { .. } => {
                // By this copy alone. The clip may have come from elsewhere before.
                if let Some(page) = copied_from(&copied.items).as_deref().and_then(Page::parse) {
                    self.want_site_icon(page, true);
                }
                self.sync_soon();
                self.out.send(WorkerEvent::StoreMutated);
                copied.lost.clone()
            }
            IngestOutcome::Unreadable { .. } => {
                Some(copied.lost.clone().unwrap_or_else(|| NotKept::Nothing {
                    app: copied.source_app.as_ref().map(|a| a.name.clone()),
                }))
            }
            IngestOutcome::Empty | IngestOutcome::SkippedByPrivacy => None,
        };
        if let Some(trouble) = trouble {
            self.out.send(WorkerEvent::NotKept(trouble));
        }
        Ok(())
    }

    /// Everything needed to put `id` on the clipboard, or why that cannot be done.
    fn load_content(&self, id: ItemId, plain_only: bool) -> Content {
        let Ok(Some(item)) = self.store.get_item(id) else {
            return Content::Gone;
        };
        if item.deleted_at_ms.is_some() {
            return Content::Gone;
        }
        match for_clipboard(&self.store, &item, plain_only) {
            Ok(items) => Content::Ready(items),
            Err(NotReady::NoPlainText) => Content::NoPlainText,
            Err(NotReady::NotHere | NotReady::Store(_)) => Content::NotHere,
        }
    }

    fn load_preview(&mut self, id: ItemId) {
        let Ok(Some(item)) = self.store.get_item(id) else {
            return;
        };
        if item.kind == ContentKind::Image {
            let full = item
                .representations
                .iter()
                .find(|r| {
                    matches!(
                        r.mime.as_str(),
                        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                    ) && r.byte_size <= MAX_PREVIEW_IMAGE_BYTES
                })
                .and_then(|r| self.store.content(id, r.blob_hash).ok().flatten());
            let thumb = || match item.details {
                ItemDetails::Image(ref meta) => meta
                    .thumb_hash
                    .and_then(|h| self.store.blobs().get_thumb(h).ok().flatten()),
                _ => None,
            };
            if let Some(bytes) = full.or_else(thumb) {
                self.out.send(WorkerEvent::FullImagePreviewLoaded {
                    id,
                    bytes: Arc::from(bytes),
                });
            }
            return;
        }

        let Some(rep) = plain_text_of(&item.representations) else {
            return;
        };
        let Ok(Some((bytes, truncated))) =
            self.store
                .content_prefix(id, rep.blob_hash, MAX_PREVIEW_TEXT_BYTES)
        else {
            return;
        };
        let mut text = shelf_store::ingest::decode_text(&rep.uti, &bytes);
        if truncated {
            text.push_str("\n\nOnly the first 64 KB is shown here. Pasting uses all of it.");
        }
        let code = if let ItemDetails::Code(ref meta) = item.details {
            Some(highlight_code(&text, meta.language, &mut self.highlighter))
        } else {
            None
        };
        self.out
            .send(WorkerEvent::FullTextPreviewLoaded { id, text, code });
    }

    fn sync_soon(&self) {
        if let Some(sync) = &self.sync {
            sync.trigger_sync_now();
        }
    }

    fn reconcile_sync(&mut self) {
        let peers = self.store.list_sync_peers(false).map_or(0, |l| l.len());
        if peers > 0 && self.sync.is_none() {
            let changed = self.out.clone();
            let on_mutation = Arc::new(move || changed.send(WorkerEvent::StoreMutated));
            let fetched = self.out.clone();
            let on_fetch =
                Arc::new(move |id, state| fetched.send(WorkerEvent::FetchUpdate { id, state }));
            let mut cfg = SyncNodeConfig::desktop(self.data_dir.clone(), self.device_id.clone());
            cfg.on_remote_mutation = Some(on_mutation);
            match SyncBridge::start(cfg, on_fetch) {
                Ok(bridge) => self.sync = Some(bridge),
                Err(err) => eprintln!("shelf-desktop: could not start sync node ({err})"),
            }
        } else if peers == 0
            && let Some(mut bridge) = self.sync.take()
        {
            bridge.shutdown();
        }
    }

    /// How the desktop repeats a held key, which tells one from a second press (`press.rs`).
    #[cfg_attr(
        not(target_os = "linux"),
        expect(
            clippy::unused_self,
            clippy::missing_const_for_fn,
            reason = "Linux only"
        )
    )]
    fn read_key_repeat(&self) {
        #[cfg(target_os = "linux")]
        if let Some(repeat_ms) = shelf_platform::linux::app::key_repeat() {
            self.out.send(WorkerEvent::KeyRepeat(repeat_ms));
        }
    }

    fn emit_status(&self) {
        let peers = self.store.list_sync_peers(false).unwrap_or_default();
        self.out.send(WorkerEvent::StatusUpdated {
            agent_policy: self.store.load_agent_policy().unwrap_or_default(),
            accessibility_granted: check_accessibility(),
            login_item_enabled: starts_at_login(),
            peers: peers
                .into_iter()
                .map(|p| Peer {
                    name: p.name,
                    trouble: p.last_error,
                })
                .collect(),
            sync_active: self.sync.is_some(),
            show_site_icons: self.show_site_icons,
            pairing: pending_pairings(&self.store, &self.data_dir).unwrap_or_default(),
        });
    }
}

/// When a clip was copied. One that was used again since says so, because its card shows how long ago
/// that was.
pub(crate) fn copied(first: WallTime, last: WallTime, now: WallTime) -> String {
    let when = format_when(first, now);
    if when == format_when(last, now) {
        when
    } else {
        format!("First copied {}", in_a_sentence(&when))
    }
}

/// Whether a newer search is already waiting, which makes this one's answer worthless.
fn is_overtaken(cmd: &WorkerCommand, waiting: &VecDeque<WorkerCommand>) -> bool {
    let WorkerCommand::Query { generation, .. } = cmd else {
        return false;
    };
    waiting
        .iter()
        .any(|w| matches!(w, WorkerCommand::Query { generation: g, .. } if g > generation))
}

fn counts(store: &ShelfStore) -> Option<(u64, u64)> {
    store
        .stats()
        .ok()
        .map(|s| (s.active_items, s.tombstoned_items))
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_core::FakeClock;

    #[test]
    fn with_nothing_to_do_the_worker_sleeps_for_good() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_000_000));
        let (tx, _events) = mpsc::channel();
        let (inbox, commands) = mpsc::channel();
        let out = Outbox {
            tx,
            waker: Arc::default(),
        };
        let mut worker = Worker::open(
            dir.path().into(),
            DeviceId::new("local:test"),
            clock.clone(),
            out,
            inbox,
            Net::real(),
        )
        .unwrap();
        assert_eq!(worker.next_deadline(), None);

        worker.handle(WorkerCommand::StartTimer {
            timer: Timer::PasteCheck,
            now_ms: clock.now_unix_ms(),
            after_ms: 20,
        });
        assert_eq!(worker.next_deadline(), Some(1_000_020));
        clock.advance(20);
        worker.do_what_is_due(clock.now_unix_ms());
        assert_eq!(worker.next_deadline(), None);
        // Setting the clock back does not put off what was due in 20 ms.
        worker.handle(WorkerCommand::StartTimer {
            timer: Timer::PasteCheck,
            now_ms: clock.now_unix_ms(),
            after_ms: 20,
        });
        clock.set(5);
        worker.do_what_is_due(clock.now_unix_ms());
        assert_eq!(worker.next_deadline(), None);

        // The socket wakes it without being polled.
        let event = ShelfNotifyEvent::ToggleShelf {
            activation_token: None,
            pressed_at_ms: None,
        };
        assert!(shelf_cli::ipc::notify_listener(dir.path(), &event));
        let woken = commands.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(woken, WorkerCommand::FromSocket(_)), "{woken:?}");
    }
}
