//! Dedicated background worker thread for `shelf-desktop`.
//!
//! Owns `ShelfStore`, `IpcListener` (`shelf.sock`), and Zstd/WebP disk I/O so the UI thread never
//! blocks on SQLite queries, compression, syntax highlighting or thumbnail reads. Never calls
//! AppKit. Strictly joins on `Drop`.

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use rune::Waker;
use rune_highlights::Highlighter;
use shelf_cli::ipc::{IpcListener, ShelfNotifyEvent};
use shelf_core::{AgentPolicy, Clock, ParsedQuery};
use shelf_platform::{ClipboardRepresentation, ClipboardSnapshot, PasteInjectorBackend};
use shelf_protocol::{
    ClipItem, ContentHash, ContentKind, DeviceId, FetchState, ItemDetails, ItemId, ItemPresence,
    RepresentationMeta,
};
use shelf_store::{
    IngestOptions, IngestOutcome, IngestSourceApp, RawRepresentation, ShelfStore, StoreConfig,
    StoreStats, ingest_clipboard_items,
};

use crate::away::Away;
use crate::model::{CardItem, CodeSpans, FilterTab, Row, card_width, highlight_code};
use crate::notice::UNDO_WINDOW_MS;
use crate::sync_bridge::SyncBridge;

/// How often `shelf.sock` is checked.
const SOCKET_POLL_MS: u64 = 30;
/// How often the database is checked for outside changes when `shelf watch` owns the socket.
const WATCH_STORE_MS: u64 = 1_000;
/// Quiet time before SQLite is asked to give memory back.
const IDLE_TRIM_MS: u64 = 60_000;
/// Grace after the undo window, so a last-moment ⌘Z always wins.
const ERASE_GRACE_MS: u64 = 1_000;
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
    fn parse(&self) -> ParsedQuery {
        let mut parsed = ParsedQuery::parse(&self.text);
        if self.filter == FilterTab::Saved {
            parsed.saved_only = true;
        } else if parsed.kind.is_none() {
            parsed.kind = self.filter.content_kind();
        }
        parsed
    }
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
}

/// Requests sent from the UI thread to the background [`ShelfWorker`].
#[derive(Debug)]
pub(crate) enum WorkerCommand {
    /// Read clips `span` of `search`, newest first, building cards for those in `detail`.
    Query {
        generation: u64,
        search: Search,
        reading: Reading,
        span: Range<usize>,
        detail: Range<usize>,
    },
    /// Build cards that were let go earlier.
    LoadCards { ids: Vec<ItemId> },
    /// Read thumbnails and app icons.
    LoadPictures {
        thumbs: Vec<ContentHash>,
        icons: Vec<ContentHash>,
    },
    /// Ingest a raw clipboard snapshot.
    IngestSnapshot(ClipboardSnapshot),
    /// Load everything needed to paste `id`.
    PreparePaste { id: ItemId, plain_only: bool },
    /// Send [`WorkerEvent::Due`] after `after_ms`.
    StartTimer { timer: Timer, after_ms: u64 },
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
    /// Refresh status metrics (Accessibility, store stats, Login Item, policy, IPC state).
    RefreshStatus,
    /// Release SQLite scratch pages (`PRAGMA shrink_memory` + passive WAL checkpoint).
    TrimMemory,
    /// Gracefully exit the worker loop.
    Shutdown,
}

/// A device that wants to share this history. The person compares `code` with the one it shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingPeer {
    pub(crate) endpoint_id: String,
    pub(crate) name: String,
    pub(crate) code: String,
}

/// A clip's content, or why there is none. A preview or label is never offered as content.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PasteAnswer {
    /// Each inner list is one pasteboard item, in the order it was copied.
    Ready(Vec<Vec<ClipboardRepresentation>>),
    /// Some of it is not on this device.
    NotHere,
    NoPlainText,
    /// The clip was erased.
    Gone,
}

/// Responses pushed from [`ShelfWorker`] back to the UI thread.
#[derive(Debug)]
pub(crate) enum WorkerEvent {
    Results {
        generation: u64,
        reading: Reading,
        rows: Vec<Row>,
        /// The oldest matching clip is included.
        complete: bool,
        total_active: u64,
    },
    Cards(Vec<CardItem>),
    /// Encoded pictures. `None` means the store does not have it.
    Pictures {
        thumbs: Vec<(ContentHash, Option<Arc<[u8]>>)>,
        icons: Vec<(ContentHash, Option<Arc<[u8]>>)>,
    },
    /// Clips changed for a reason other than a command from the UI.
    StoreMutated,
    /// Another device was just heard from, so what it had out of reach may be fetched now.
    PeerSeen,
    /// Signals the UI to toggle shelf visibility (received via `shelf toggle` over `shelf.sock`),
    /// optionally carrying a Wayland/X11 activation token for compositor-authorized focus.
    ToggleRequested {
        activation_token: Option<String>,
    },
    Paste {
        id: ItemId,
        answer: PasteAnswer,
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
        stats: StoreStats,
        agent_policy: AgentPolicy,
        accessibility_granted: bool,
        login_item_enabled: bool,
        ipc_listening: bool,
        sync_peer_count: usize,
        sync_active: bool,
        pairing: Vec<PendingPeer>,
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
    ) -> std::io::Result<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCommand>();
        let (ev_tx, ev_rx) = mpsc::channel::<WorkerEvent>();
        let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
        let waker_bg = Arc::clone(&waker);

        let handle = std::thread::Builder::new()
            .name("shelf-worker".into())
            .spawn(move || {
                let outbox = Outbox {
                    tx: ev_tx,
                    waker: waker_bg,
                };
                if let Some(mut worker) = Worker::open(data_dir, device_id, clock, outbox) {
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

/// Everything the worker thread owns.
struct Worker {
    store: ShelfStore,
    data_dir: PathBuf,
    device_id: DeviceId,
    clock: Arc<dyn Clock>,
    out: Outbox,
    ipc: Option<IpcListener>,
    sync: Option<SyncBridge>,
    highlighter: Highlighter,
    timers: Vec<(u64, Timer)>,
    /// Hidden clips and when each stops being recoverable.
    erasures: Vec<(u64, ItemId)>,
    next_socket_check: u64,
    next_store_check: u64,
    trim_at: Option<u64>,
    last_counts: Option<(u64, u64)>,
}

impl Worker {
    fn open(
        data_dir: PathBuf,
        device_id: DeviceId,
        clock: Arc<dyn Clock>,
        out: Outbox,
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
        let ipc = match IpcListener::bind(&data_dir) {
            Ok(listener) => Some(listener),
            Err(err) => {
                eprintln!(
                    "shelf-desktop: IPC socket already owned ({err}); falling back to DB watch"
                );
                None
            }
        };
        let mut worker = Self {
            last_counts: counts(&store),
            store,
            data_dir,
            device_id,
            clock,
            out,
            ipc,
            sync: None,
            highlighter: Highlighter::new(),
            timers: Vec::new(),
            erasures: Vec::new(),
            next_socket_check: 0,
            next_store_check: 0,
            trim_at: None,
        };
        worker.reconcile_sync();
        worker.emit_status();
        Some(worker)
    }

    fn run(&mut self, inbox: &Receiver<WorkerCommand>) {
        let mut waiting: VecDeque<WorkerCommand> = VecDeque::new();
        loop {
            if waiting.is_empty() {
                let now = self.clock.now_unix_ms();
                let wait = Duration::from_millis(self.next_deadline().saturating_sub(now));
                match inbox.recv_timeout(wait) {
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
                self.trim_at = Some(self.clock.now_unix_ms().saturating_add(IDLE_TRIM_MS));
                if !is_overtaken(&cmd, &waiting) {
                    self.handle(cmd);
                }
            }
            self.do_what_is_due();
        }
        if let Some(mut sync) = self.sync.take() {
            sync.shutdown();
        }
        drop(self.store.trim_memory());
    }

    fn next_deadline(&self) -> u64 {
        let watch = if self.ipc.is_some() {
            self.next_socket_check
        } else {
            self.next_store_check
        };
        self.timers
            .iter()
            .map(|(at, _)| *at)
            .chain(self.erasures.iter().map(|(at, _)| *at))
            .chain(self.trim_at)
            .fold(watch, u64::min)
    }

    fn do_what_is_due(&mut self) {
        let now = self.clock.now_unix_ms();
        let mut due = Vec::new();
        self.timers.retain(|(at, timer)| {
            let is_due = *at <= now;
            if is_due {
                due.push(*timer);
            }
            !is_due
        });
        for timer in due {
            self.out.send(WorkerEvent::Due(timer));
        }

        let mut expired = Vec::new();
        self.erasures.retain(|(at, id)| {
            let is_due = *at <= now;
            if is_due {
                expired.push(*id);
            }
            !is_due
        });
        for id in expired {
            if self.store.erase_item(id, self.clock.as_ref()).is_ok() {
                self.sync_soon();
            }
        }

        if self.trim_at.is_some_and(|at| at <= now) {
            self.trim_at = None;
            drop(self.store.trim_memory());
        }

        if self.ipc.is_some() {
            if self.next_socket_check <= now {
                self.next_socket_check = now + SOCKET_POLL_MS;
                let events = self
                    .ipc
                    .as_ref()
                    .map(IpcListener::drain_events)
                    .unwrap_or_default();
                self.on_socket_events(events);
            }
        } else if self.next_store_check <= now {
            self.next_store_check = now + WATCH_STORE_MS;
            let seen = counts(&self.store);
            if seen.is_some() && seen != self.last_counts {
                self.last_counts = seen;
                self.out.send(WorkerEvent::StoreMutated);
            }
        }
    }

    fn on_socket_events(&mut self, events: Vec<ShelfNotifyEvent>) {
        let mut mutated = false;
        for ev in events {
            match ev {
                ShelfNotifyEvent::ToggleShelf { activation_token } => {
                    self.out
                        .send(WorkerEvent::ToggleRequested { activation_token });
                }
                ShelfNotifyEvent::SyncUpdated => {
                    self.reconcile_sync();
                    self.emit_status();
                    mutated = true;
                }
                _ => mutated = true,
            }
        }
        if mutated {
            self.out.send(WorkerEvent::StoreMutated);
        }
    }

    fn handle(&mut self, cmd: WorkerCommand) {
        match cmd {
            WorkerCommand::Query {
                generation,
                search,
                reading,
                span,
                detail,
            } => {
                if let Some((rows, complete, total_active)) = self.read(&search, span, &detail) {
                    self.out.send(WorkerEvent::Results {
                        generation,
                        reading,
                        rows,
                        complete,
                        total_active,
                    });
                }
            }
            WorkerCommand::LoadCards { ids } => {
                let mut cards = Vec::with_capacity(ids.len());
                for id in ids {
                    if let Ok(Some(item)) = self.store.get_item(id) {
                        cards.push(self.card(&item));
                    }
                }
                self.out.send(WorkerEvent::Cards(cards));
            }
            WorkerCommand::LoadPictures { thumbs, icons } => {
                let read = |hashes: Vec<ContentHash>| {
                    hashes
                        .into_iter()
                        .map(|h| {
                            let bytes = self.store.blobs().get_thumb(h).ok().flatten();
                            (h, bytes.map(Arc::from))
                        })
                        .collect()
                };
                self.out.send(WorkerEvent::Pictures {
                    thumbs: read(thumbs),
                    icons: read(icons),
                });
            }
            WorkerCommand::IngestSnapshot(snap) => self.ingest(snap),
            WorkerCommand::PreparePaste { id, plain_only } => {
                let answer = self.prepare_paste(id, plain_only);
                self.out.send(WorkerEvent::Paste { id, answer });
            }
            WorkerCommand::StartTimer { timer, after_ms } => {
                let at = self.clock.now_unix_ms().saturating_add(after_ms);
                self.timers.push((at, timer));
            }
            WorkerCommand::ToggleSaved { id, saved } => {
                if self.store.set_saved(id, saved, self.clock.as_ref()).is_ok() {
                    self.sync_soon();
                }
            }
            WorkerCommand::DeleteItem { id } => {
                if matches!(self.store.hide_item(id, self.clock.as_ref()), Ok(true)) {
                    let at = self.clock.now_unix_ms() + UNDO_WINDOW_MS + ERASE_GRACE_MS;
                    self.erasures.push((at, id));
                }
            }
            WorkerCommand::RestoreItem { id } => {
                self.erasures.retain(|(_, pending)| *pending != id);
                drop(self.store.restore_item(id));
            }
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
            WorkerCommand::RefreshStatus => {
                self.reconcile_sync();
                self.emit_status();
            }
            WorkerCommand::TrimMemory => drop(self.store.trim_memory()),
            WorkerCommand::Shutdown => {}
        }
    }

    /// Reads `span` in chunks, so asking for all of history never holds all of it at once.
    fn read(
        &mut self,
        search: &Search,
        span: Range<usize>,
        detail: &Range<usize>,
    ) -> Option<(Vec<Row>, bool, u64)> {
        let parsed = search.parse();
        let mut rows = Vec::new();
        let mut at = span.start;
        loop {
            let want = READ_CHUNK.min(span.end.saturating_sub(at));
            let page = self.store.search(&parsed, want, at).ok()?;
            let got = page.items.len();
            for (index, item) in (at..).zip(&page.items) {
                rows.push(Row {
                    id: item.id,
                    recency_ms: item.updated_at_ms,
                    width: card_width(item),
                    card: detail.contains(&index).then(|| Box::new(self.card(item))),
                });
            }
            at += got;
            if got < want || at >= span.end {
                self.highlighter.shrink_idle();
                return Some((rows, got < want, page.total_active));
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
        CardItem::from_clip(item, away, &mut self.highlighter)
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

    /// Devices waiting for a person to say yes.
    ///
    /// Connects to `ShelfStore::list_pending_peers` once pairing has a pending state. Until then
    /// nothing can be waiting.
    #[expect(
        clippy::unused_self,
        reason = "reads the store once pending peers exist"
    )]
    fn pending_peers(&self) -> Vec<PendingPeer> {
        Vec::new()
    }

    /// Connects to `ShelfStore::{approve_peer, reject_peer}`, like [`Self::pending_peers`].
    #[expect(
        clippy::unused_self,
        reason = "writes the store once pending peers exist"
    )]
    fn answer_pairing(&self, endpoint_id: &str, allow: bool) {
        eprintln!("shelf-desktop: pairing answer for {endpoint_id}: {allow}");
    }

    fn ingest(&mut self, snap: ClipboardSnapshot) {
        if snap.is_internal || snap.items.is_empty() {
            return;
        }
        let raw_items: Vec<Vec<RawRepresentation>> = snap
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
        let source_app = snap.source_app.map(|a| IngestSourceApp {
            bundle_id: a.bundle_id,
            name: a.name,
            accent_argb: None,
            icon_png: a.icon_png,
        });
        let privacy = self.store.load_privacy_policy().unwrap_or_default();
        if let Ok(IngestOutcome::Stored { .. }) = ingest_clipboard_items(
            &mut self.store,
            &raw_items,
            source_app.as_ref(),
            &privacy,
            &self.device_id,
            self.clock.as_ref(),
            &IngestOptions::default(),
        ) {
            self.sync_soon();
            self.out.send(WorkerEvent::StoreMutated);
        }
    }

    /// Everything needed to put `id` on the clipboard, or why that cannot be done.
    fn prepare_paste(&self, id: ItemId, plain_only: bool) -> PasteAnswer {
        let Ok(Some(item)) = self.store.get_item(id) else {
            return PasteAnswer::Gone;
        };
        if item.deleted_at_ms.is_some() {
            return PasteAnswer::Gone;
        }
        let mut by_item: BTreeMap<u32, Vec<&RepresentationMeta>> = BTreeMap::new();
        for rep in &item.representations {
            by_item.entry(rep.item_index).or_default().push(rep);
        }
        if plain_only {
            let texts: Vec<&RepresentationMeta> = by_item
                .values()
                .filter_map(|reps| plain_text_of(reps.iter().copied()))
                .collect();
            if texts.is_empty() {
                return PasteAnswer::NoPlainText;
            }
            let mut lines = Vec::with_capacity(texts.len());
            for rep in texts {
                let Ok(Some(bytes)) = self.store.blobs().get_blob(rep.blob_hash) else {
                    return PasteAnswer::NotHere;
                };
                lines.push(shelf_store::ingest::decode_text(&rep.uti, &bytes));
            }
            return PasteAnswer::Ready(vec![vec![ClipboardRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: lines.join("\n").into_bytes(),
            }]]);
        }
        if self.store.item_presence(&item) != ItemPresence::Here {
            return PasteAnswer::NotHere;
        }
        let mut items = Vec::with_capacity(by_item.len());
        for reps in by_item.values() {
            let mut out = Vec::with_capacity(reps.len());
            for rep in reps {
                if rep.uti == shelf_platform::SHELF_INTERNAL_UTI {
                    continue;
                }
                let Ok(Some(bytes)) = self.store.blobs().get_blob(rep.blob_hash) else {
                    return PasteAnswer::NotHere;
                };
                out.push(ClipboardRepresentation {
                    uti: rep.uti.clone(),
                    bytes,
                });
            }
            if !out.is_empty() {
                items.push(out);
            }
        }
        if items.is_empty() {
            return PasteAnswer::NotHere;
        }
        PasteAnswer::Ready(items)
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
                .and_then(|r| self.store.blobs().get_blob(r.blob_hash).ok().flatten());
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
        let Ok(Some((bytes, truncated))) = self
            .store
            .blobs()
            .get_blob_prefix(rep.blob_hash, MAX_PREVIEW_TEXT_BYTES)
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
            let on_mutation = Arc::new(move || {
                changed.send(WorkerEvent::PeerSeen);
                changed.send(WorkerEvent::StoreMutated);
            });
            let fetched = self.out.clone();
            let on_fetch =
                Arc::new(move |id, state| fetched.send(WorkerEvent::FetchUpdate { id, state }));
            match SyncBridge::start(
                self.data_dir.clone(),
                self.device_id.clone(),
                on_mutation,
                on_fetch,
            ) {
                Ok(bridge) => self.sync = Some(bridge),
                Err(err) => eprintln!("shelf-desktop: could not start sync node ({err})"),
            }
        } else if peers == 0
            && let Some(mut bridge) = self.sync.take()
        {
            bridge.shutdown();
        }
    }

    fn emit_status(&self) {
        let Ok(stats) = self.store.stats() else {
            return;
        };
        self.out.send(WorkerEvent::StatusUpdated {
            stats,
            agent_policy: self.store.load_agent_policy().unwrap_or_default(),
            accessibility_granted: check_accessibility(),
            login_item_enabled: matches!(
                rune::login_item::status(),
                rune::login_item::LoginItemStatus::Enabled
            ),
            ipc_listening: self.ipc.is_some(),
            sync_peer_count: self.store.list_sync_peers(false).map_or(0, |l| l.len()),
            sync_active: self.sync.is_some(),
            pairing: self.pending_peers(),
        });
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

/// The representation that reads as text, preferring real text over an address.
fn plain_text_of<'a>(
    reps: impl IntoIterator<Item = &'a RepresentationMeta>,
) -> Option<&'a RepresentationMeta> {
    const TEXT: [&str; 7] = [
        "public.utf8-plain-text",
        "public.plain-text",
        "public.text",
        "public.utf16-plain-text",
        "public.utf16-external-plain-text",
        "public.url",
        "public.file-url",
    ];
    reps.into_iter()
        .filter_map(|rep| Some((TEXT.iter().position(|uti| *uti == rep.uti)?, rep)))
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, rep)| rep)
}

fn counts(store: &ShelfStore) -> Option<(u64, u64)> {
    store
        .stats()
        .ok()
        .map(|s| (s.active_items, s.tombstoned_items))
}
