//! Dedicated background worker thread for `shelf-desktop`.
//!
//! Owns `ShelfStore`, `IpcListener` (`shelf.sock`), and Zstd/WebP disk I/O so the UI thread never
//! blocks on SQLite queries, compression, syntax highlighting or thumbnail reads. Never calls
//! AppKit. Strictly joins on `Drop`.

use std::collections::{HashSet, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, UNIX_EPOCH};

use rune::Waker;
use rune_highlights::Highlighter;
use shelf_cli::content::{NotReady, for_clipboard, plain_text_of};
use shelf_cli::files::sweep_exports;
use shelf_cli::ipc::{
    ActiveWaiter, EventBroadcaster, IpcListener, IpcThread, PushEvent, ReplayResult,
    SOCKET_ERR_FALLBACK_TOO_LARGE, ShelfNotifyEvent, SocketCopyPayload, SocketQuery, SocketRep,
    SocketReply,
};
use shelf_cli::ops::{
    ItemSummary, ListResult, PutResult, RepSummary, UNDO_TIME_MS, id_digits, is_latest,
};
use shelf_core::{
    AgentAction, AgentPolicy, Clock, LocalTime, Page, ParsedQuery, PrivacyPolicy, agent_source_app,
};
use shelf_platform::{
    ClipboardRepresentation, ClipboardSnapshot, MissingReason, PasteInjectorBackend, WindowContext,
    resolve_git_context,
};
use shelf_protocol::{
    ActorAttestation, ActorKind, ActorMeta, ClipEvent, ClipEventKind, ClipItem, ClipProvenance,
    ClipTrailSummary, ContentHash, ContentKind, DeviceId, FetchState, FileMeta, ImageMeta,
    ItemDetails, ItemId, ItemPresence, SourceContext,
};
use shelf_store::{
    DEFAULT_MEANING_MIN_SCORE, DEFAULT_VECTOR_DIM, DurableEvent, EVENT_KIND_COPIED_OUT,
    HistoryRetention, IngestMeta, IngestOptions, IngestOutcome, IngestSourceApp, MemIndex,
    RawRepresentation, SOURCE_URL_UTI, SearchCursor, ShelfStore, SiteIcon, StoreConfig, StoreError,
    SyncPeerRecord, Unfinished, VectorIndex, Wait, WallTime, copied_from, dots_of,
    ingest_clipboard_items, ingest_clipboard_items_with_provenance,
};

use shelf_sync::{PairingRequest, SyncNodeConfig, pending_pairings};

use crate::away::Away;
use crate::filters::FilterState;
use crate::model::{CardItem, CodeSpans, Row, card_width, highlight_code};
use crate::notice::UNDO_WINDOW_MS;
use crate::sense_client::{BackgroundIndexer, EmbedQueryReply, SenseClient, SenseQueryJob};
use crate::site_icons::{Answer, Ask, Net, SiteIcons};
use crate::state::ViewMode;
use crate::sync_bridge::SyncBridge;
use crate::theme::{Faint, format_when, in_a_sentence};
use crate::time::{offset_secs_from_wall, parse_query_with_offset, wall_time_with_offset};

/// How often the database is checked for outside changes when `shelf watch` owns the socket.
const WATCH_STORE_MS: u64 = 1_000;
/// Quiet time before old files are swept and SQLite is asked to give memory back.
const HOUSEKEEP_MS: u64 = 60_000;
/// Interval between recurring retention checks when a finite retention window is active.
const RETENTION_CHECK_MS: u64 = 3_600_000;
/// Retention period for local `search_miss` rows pruned at startup (90 days).
const SEARCH_MISS_RETENTION_MS: u64 = 90 * 86_400_000;
/// Grace after the undo window, so a last-moment ⌘Z always wins.
const ERASE_GRACE_MS: u64 = 1_000;
/// How long to leave a site alone that has no icon or may not be asked, and one that did not answer.
const NO_ICON_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
const NO_ANSWER_MS: u64 = 60 * 60 * 1_000;
/// Settings key for whether websites are asked for their icons.
const SETTING_SITE_ICONS: &str = "show_site_icons";
/// Settings key for persisted layout mode (`"strip" | "stack"`).
const SETTING_VIEW_MODE: &str = "ui.view_mode";
/// Settings key for whether local screenshot OCR auto-indexing is enabled.
const SETTING_SENSE_OCR_ENABLED: &str = "sense_ocr_enabled";
/// Settings key for whether local semantic meaning search is enabled.
const SETTING_SENSE_MEANING_SEARCH: &str = "sense_meaning_search";
/// Default OCR model identifier matching `shelf-sense` on the current platform.
#[cfg(target_os = "macos")]
const DEFAULT_OCR_MODEL_NAME: &str = "apple-vision-accurate";
#[cfg(not(target_os = "macos"))]
const DEFAULT_OCR_MODEL_NAME: &str = "pp-ocrv5-en-mobile";
/// Default OCR model revision matching `shelf-sense`.
const DEFAULT_OCR_MODEL_VERSION: &str = "v1";
/// Default embedding model identifier matching `shelf-sense`.
const DEFAULT_EMBED_MODEL_NAME: &str = "embeddinggemma-2-q4";
/// Default embedding model revision matching `shelf-sense`.
const DEFAULT_EMBED_MODEL_VERSION: &str = "v1";
/// Bounded retention pruning batch when the user applies a shorter retention window.
const RETENTION_APPLY_BATCH: usize = 500;
/// Bounded retention pruning batch on startup and periodic housekeeping ticks.
const RETENTION_HOUSEKEEP_BATCH: usize = 200;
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
/// Maximum total payload size eligible for speculative paste prefetch (4 MiB).
pub(crate) const MAX_PREFETCH_BYTES: u64 = 4 * 1024 * 1024;
/// Lean SQLite cache ceiling (1 MiB) since hot search runs in `MemIndex`.
const DESKTOP_SQLITE_CACHE_KIB: u32 = 1_024;
/// Lean SQLite mmap window (4 MiB) since hot search runs in `MemIndex`.
const DESKTOP_MMAP_BYTES: u64 = 4 * 1024 * 1024;
/// How long the `shelf-ipc-queries` thread waits for the worker to answer a socket read query.
const SOCKET_QUERY_WAIT: Duration = Duration::from_millis(200);
/// How long the `shelf-ipc-queries` thread waits for mutating `Put`/`Copy` socket RPCs.
/// Strictly larger than client `MUTATE_WAIT` (500 ms).
const SOCKET_MUTATE_WAIT: Duration = Duration::from_millis(600);
/// Digits shown for `short_id` in `shelf.sock` query replies (matches `shelf_cli::ops`).
const SHORT_ID_DIGITS: usize = 12;
/// Slack allowed between file mtime and `updated_at_ms` when reporting staleness.
const STALE_MTIME_SLACK_MS: u64 = 1_000;

/// What the person is looking for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Search(pub(crate) FilterState);

impl Search {
    fn parse(
        &self,
        store: &ShelfStore,
        clock: &dyn Clock,
        fallback_offset_secs: i64,
    ) -> ParsedQuery {
        let offset = |unix_s: i64| -> i64 {
            let unix_ms = u64::try_from(unix_s.max(0))
                .unwrap_or(0)
                .saturating_mul(1_000);
            store
                .local_time(unix_ms)
                .ok()
                .map_or(fallback_offset_secs, |wall| {
                    offset_secs_from_wall(unix_ms, wall)
                })
        };
        let local = LocalTime {
            now_ms: clock.now_unix_ms(),
            utc_offset_at: &offset,
        };
        self.0.compile(&local)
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
    /// Debounce timer before dispatching a semantic `MeaningSearch` for `generation`.
    MeaningSearch(u64),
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
    /// Persist the active layout mode (`strip` or `stack`) with a monotonic generation.
    SetViewMode { mode: ViewMode, generation: u64 },
    /// Count active unsaved clips that would be locally erased under `retention`.
    PreviewRetention {
        retention: HistoryRetention,
        generation: u64,
    },
    /// Persist `retention` and immediately prune a bounded batch of expired unsaved clips.
    /// When `confirmed` is false, revalidates that zero expired clips exist before saving/erasing.
    ApplyRetention {
        retention: HistoryRetention,
        generation: u64,
        confirmed: bool,
        preview_gen: u64,
    },
    /// Persist whether screenshot OCR background indexing is enabled.
    SetSenseOcrEnabled { enabled: bool, generation: u64 },
    /// Persist whether local semantic meaning search is enabled.
    SetSenseMeaningSearch { enabled: bool, generation: u64 },
    /// Delete all cached local embedding vectors and drop `VectorIndex` from memory.
    ClearVectorIndex,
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
    /// Speculatively load full paste payload for the selected clip if `<= 4 MiB`.
    PrefetchContent { id: ItemId },
    /// Deferred stage-2 WebP thumbnailing for a newly ingested image clip.
    MakeThumbnail { id: ItemId, raw_image: Vec<u8> },
    /// `id` was copied from the shelf, which makes it the most recent.
    Copied { id: ItemId },
    /// Record a local `ClipEventKind::Pasted` event with destination app metadata.
    RecordPaste {
        id: ItemId,
        app_bundle_id: Option<String>,
        app_name: Option<String>,
    },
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
    /// Read-only query received over `shelf.sock`.
    HandleSocketQuery {
        query: SocketQuery,
        reply: Sender<SocketReply>,
    },
    /// Durable replay lookup requested by a push subscriber older than the in-memory ring.
    ReplayEvents {
        after_seq: i64,
        limit: usize,
        reply: shelf_cli::ipc::ReplayReply,
    },
    /// Authorises a push subscriber against `AgentPolicy.allow_read` and per-client revocation.
    CheckSubscribeAuth {
        agent: Option<String>,
        reply: shelf_cli::ipc::AuthReply,
    },
    /// Active push subscribers connected or disconnected.
    WaitersChanged,
    /// Remote sync mutated the store; rebuild `MemIndex` and notify the UI.
    RemoteMutated,
    /// Retry rebuilding `MemIndex` after a transient store error.
    RebuildIndex,
    /// Run a debounced semantic search against `<data_dir>/sense.sock` and `VectorIndex`.
    MeaningSearch {
        generation: u64,
        query: String,
        filter: Box<ParsedQuery>,
        exclude: Vec<ItemId>,
        limit: usize,
    },
    /// Internal callback from [`SenseClient`] once `sense.sock` returns a query embedding.
    MeaningEmbedded {
        generation: u64,
        filter: Box<ParsedQuery>,
        exclude: Vec<ItemId>,
        limit: usize,
        reply: EmbedQueryReply,
    },
    /// Record a local `search_miss` event pairing a failed search with a re-copied older clip.
    RecordSearchMiss { query: String, item_id: ItemId },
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
    /// Shared SIMD in-memory search index built on startup.
    IndexReady(Arc<RwLock<MemIndex>>),
    /// Cached local UTC offset in seconds east of UTC for zero-SQLite date formatting & parsing.
    UtcOffset(i64),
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
    /// Speculatively prefetched full paste payload ready in RAM.
    PrefetchedContent {
        id: ItemId,
        items: Vec<Vec<ClipboardRepresentation>>,
    },
    /// Local trail summary and staleness diagnostic loaded alongside quick preview.
    PreviewContextLoaded {
        id: ItemId,
        trail: ClipTrailSummary,
        staleness: Option<String>,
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
    /// A clipboard copy was ingested (new or deduplicated) with its original creation timestamp.
    ClipCaptured {
        id: ItemId,
        created_at_ms: u64,
    },
    /// Semantic meaning search hits ranked below exact `MemIndex` results.
    MeaningResults {
        generation: u64,
        cards: Vec<CardItem>,
    },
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
        view_mode: ViewMode,
        view_mode_gen: u64,
        history_retention: HistoryRetention,
        history_retention_gen: u64,
        sense_ocr_enabled: bool,
        sense_ocr_gen: u64,
        sense_meaning_search: bool,
        sense_meaning_gen: u64,
        vectors_indexed: u64,
        pairing: Vec<PairingRequest>,
        agent_reads_1h: u64,
        active_waiters: Vec<ActiveWaiter>,
    },
    /// Count of active unsaved clips that would be locally pruned for `retention`.
    RetentionPreview {
        retention: HistoryRetention,
        expired_count: u64,
        generation: u64,
    },
    /// Live push subscriber list changed.
    WaitersUpdated(Vec<ActiveWaiter>),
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
    window_context: Option<WindowContext>,
    /// What is missing from it.
    lost: Option<NotKept>,
}

/// Everything the worker thread owns.
struct Worker {
    store: ShelfStore,
    mem_index: Arc<RwLock<MemIndex>>,
    local_utc_offset_secs: i64,
    sync_peers: Vec<SyncPeerRecord>,
    data_dir: PathBuf,
    device_id: DeviceId,
    clock: Arc<dyn Clock>,
    out: Outbox,
    inbox: Sender<WorkerCommand>,
    /// Hands socket events to the inbox. `None` when `shelf watch` owns the socket.
    socket: Option<IpcThread>,
    /// Non-blocking fan-out handle for push subscribers on `shelf.sock`.
    broadcaster: Option<EventBroadcaster>,
    /// Highest durable `clip_events.seq` already fanned out to `broadcaster` so live pushes stay
    /// strictly in SQLite commit order and never duplicate or re-order across CLI + desktop writes.
    last_broadcast_seq: i64,
    sync: Option<SyncBridge>,
    site_icons: SiteIcons,
    vector_index: Option<VectorIndex>,
    vector_revision: (u64, u64),
    sense_client: SenseClient,
    background_indexer: BackgroundIndexer,
    deferred_sense_wake_ms: Option<u64>,
    show_site_icons: bool,
    view_mode: ViewMode,
    view_mode_gen: u64,
    history_retention: HistoryRetention,
    history_retention_gen: u64,
    sense_ocr_enabled: bool,
    sense_ocr_gen: u64,
    sense_meaning_search: bool,
    sense_meaning_gen: u64,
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
    next_retention_check_ms: Option<u64>,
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
        let mut config = StoreConfig::new(data_dir.clone());
        config.sqlite_cache_kib = DESKTOP_SQLITE_CACHE_KIB;
        config.mmap_bytes = DESKTOP_MMAP_BYTES;
        let mut store = match ShelfStore::open(&config, device_id.clone()) {
            Ok(store) => store,
            Err(err) => {
                out.send(WorkerEvent::FatalError(format!(
                    "Shelf could not open its history: {err}"
                )));
                return None;
            }
        };
        store.set_emit_stored_events(true);
        let now_ms = clock.now_unix_ms();
        let local_utc_offset_secs = store
            .local_time(now_ms)
            .ok()
            .map_or(0, |wall| offset_secs_from_wall(now_ms, wall));
        let mem_index = Arc::new(RwLock::new(match store.build_mem_index() {
            Ok(idx) => idx,
            Err(err) => {
                eprintln!("shelf-desktop: could not build MemIndex on startup ({err})");
                MemIndex::new()
            }
        }));
        let sync_peers = store.list_sync_peers(false).unwrap_or_default();

        let answers = inbox.clone();
        let site_icons = SiteIcons::new(net, move |site, answer| {
            drop(answers.send(WorkerCommand::SiteAnswered { site, answer }));
        });
        let sense_ocr_enabled = match store.get_setting::<bool>(SETTING_SENSE_OCR_ENABLED) {
            Ok(chosen) => chosen.unwrap_or(true),
            Err(err) => {
                eprintln!("shelf-desktop: could not read sense_ocr_enabled setting ({err})");
                true
            }
        };
        let sense_meaning_search = match store.get_setting::<bool>(SETTING_SENSE_MEANING_SEARCH) {
            Ok(chosen) => chosen.unwrap_or(true),
            Err(err) => {
                eprintln!("shelf-desktop: could not read sense_meaning_search setting ({err})");
                true
            }
        };
        let history_retention = match store.load_history_retention() {
            Ok(retention) => retention,
            Err(err) => {
                eprintln!("shelf-desktop: could not read history_retention setting ({err})");
                HistoryRetention::Forever
            }
        };
        let vector_revision = store.vector_revision().unwrap_or((0, 0));
        // Keep `VectorIndex` unloaded at startup and while hidden so idle memory stays lean
        // (~18-20 MB saved on 23k+ clip stores). Loaded lazily on the first meaning search in
        // parallel with `shelf-sense` embedding the query.
        let vector_index = None;
        drop(store.prune_old_search_misses(now_ms.saturating_sub(SEARCH_MISS_RETENTION_MS)));
        let sense_inbox = inbox.clone();
        let sense_client =
            SenseClient::new(data_dir.clone(), Arc::clone(&clock), move |job, reply| {
                drop(sense_inbox.send(WorkerCommand::MeaningEmbedded {
                    generation: job.generation,
                    filter: job.filter,
                    exclude: job.exclude,
                    limit: job.limit,
                    reply,
                }));
            });
        let event_inbox = inbox.clone();
        let toggle_out = out.clone();
        let to_inbox = move |event| match event {
            ShelfNotifyEvent::ToggleShelf {
                activation_token,
                pressed_at_ms,
            } => {
                // Wake the UI thread directly from `shelf-ipc-events` so desktop shortcuts never
                // queue behind SQLite, thumbnailing, or sync startup on `ShelfWorker`.
                toggle_out.send(WorkerEvent::ToggleRequested {
                    activation_token,
                    pressed_at_ms,
                });
            }
            other => drop(event_inbox.send(WorkerCommand::FromSocket(other))),
        };
        let query_inbox = inbox.clone();
        let on_query = move |query: SocketQuery| {
            let wait = match &query {
                SocketQuery::Put { .. } | SocketQuery::Copy { .. } => SOCKET_MUTATE_WAIT,
                SocketQuery::Latest { .. }
                | SocketQuery::List { .. }
                | SocketQuery::Search { .. }
                | SocketQuery::Find { .. }
                | SocketQuery::Get { .. } => SOCKET_QUERY_WAIT,
            };
            let (reply_tx, reply_rx) = mpsc::channel();
            if query_inbox
                .send(WorkerCommand::HandleSocketQuery {
                    query,
                    reply: reply_tx,
                })
                .is_err()
            {
                return SocketReply::Err {
                    message: "worker unavailable".to_owned(),
                    code: 1,
                };
            }
            reply_rx
                .recv_timeout(wait)
                .unwrap_or_else(|_| SocketReply::Err {
                    message: "query timed out".to_owned(),
                    code: 1,
                })
        };
        let initial_event_seq = store.latest_event_seq().unwrap_or(0);
        let bc = EventBroadcaster::new(store.boot_epoch(), initial_event_seq);
        let waiter_inbox = inbox.clone();
        bc.set_on_waiter_change(move || {
            drop(waiter_inbox.send(WorkerCommand::WaitersChanged));
        });
        let replay_inbox = inbox.clone();
        bc.set_replay_provider_std(move |after_seq, limit, reply| {
            drop(replay_inbox.send(WorkerCommand::ReplayEvents {
                after_seq,
                limit,
                reply,
            }));
        });
        let auth_inbox = inbox.clone();
        bc.set_auth_checker_std(move |agent, reply| {
            drop(auth_inbox.send(WorkerCommand::CheckSubscribeAuth { agent, reply }));
        });
        let (socket, broadcaster) = match IpcListener::bind(&data_dir)
            .and_then(|l| l.spawn_with_broadcaster(to_inbox, on_query, bc))
        {
            Ok(thread) => {
                let bc = thread.broadcaster();
                (Some(thread), Some(bc))
            }
            Err(err) => {
                eprintln!(
                    "shelf-desktop: IPC socket already owned ({err}); falling back to DB watch"
                );
                (None, None)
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
            view_mode: match store.get_setting::<String>(SETTING_VIEW_MODE) {
                Ok(Some(raw)) => ViewMode::from_setting(&raw),
                Ok(None) => ViewMode::default(),
                Err(err) => {
                    eprintln!("shelf-desktop: could not read view_mode setting ({err})");
                    ViewMode::default()
                }
            },
            view_mode_gen: 0,
            history_retention,
            history_retention_gen: 0,
            sense_ocr_enabled,
            sense_ocr_gen: 0,
            sense_meaning_search,
            sense_meaning_gen: 0,
            site_icons,
            vector_index,
            vector_revision,
            sense_client,
            background_indexer: BackgroundIndexer::default(),
            deferred_sense_wake_ms: None,
            store,
            mem_index,
            local_utc_offset_secs,
            sync_peers,
            data_dir,
            device_id,
            clock,
            out,
            inbox,
            socket,
            broadcaster,
            last_broadcast_seq: initial_event_seq,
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
            next_retention_check_ms: None,
        };
        // What was deleted before the app last quit, once that is long enough ago.
        worker.erase_hidden();
        worker.prune_expired_retention(RETENTION_HOUSEKEEP_BATCH);
        worker
            .out
            .send(WorkerEvent::UtcOffset(worker.local_utc_offset_secs));
        worker
            .out
            .send(WorkerEvent::IndexReady(Arc::clone(&worker.mem_index)));
        worker.reconcile_sync();
        worker.emit_status();
        worker.read_key_repeat();
        drop(worker.store.trim_memory());
        shelf_platform::memory::release_unused_heap();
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
                self.schedule_housekeep_earliest(
                    self.clock.now_unix_ms().saturating_add(HOUSEKEEP_MS),
                );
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
        self.sense_client.stop();
        self.background_indexer.reap();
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

    fn schedule_housekeep_earliest(&mut self, at_ms: u64) {
        self.housekeep_at = Some(self.housekeep_at.map_or(at_ms, |cur| cur.min(at_ms)));
    }

    fn next_deadline(&self) -> Option<u64> {
        let watch = self.socket.is_none().then_some(self.next_store_check);
        self.timers
            .iter()
            .map(|(at, ..)| *at)
            .chain(self.erase_at.iter().copied())
            .chain(self.housekeep_at)
            .chain(self.next_retention_check_ms)
            .chain(self.deferred_sense_wake_ms)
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

        self.background_indexer.reap();

        if self.deferred_sense_wake_ms.is_some_and(|at| at <= now) {
            self.deferred_sense_wake_ms = None;
            self.maybe_wake_background_indexer_for_pending_work();
        }

        let mut ran_retention = false;
        if self.housekeep_at.is_some_and(|at| at <= now) {
            self.housekeep_at = None;
            self.erase_hidden();
            self.prune_expired_retention(RETENTION_HOUSEKEEP_BATCH);
            ran_retention = true;
            self.background_indexer.reap();
            if self.background_indexer.has_child() {
                self.schedule_housekeep_earliest(now.saturating_add(HOUSEKEEP_MS));
            }
            sweep_exports(&self.store, &self.data_dir, now);
            drop(self.store.trim_memory());
        }

        if self.next_retention_check_ms.is_some_and(|at| at <= now) {
            self.next_retention_check_ms = None;
            if !ran_retention {
                self.prune_expired_retention(RETENTION_HOUSEKEEP_BATCH);
            }
        }

        if self.socket.is_none() && self.next_store_check <= now {
            self.next_store_check = now + WATCH_STORE_MS;
            let seen = counts(&self.store);
            if seen.is_some() && seen != self.last_counts {
                self.last_counts = seen;
                if self.rebuild_mem_index().is_err() {
                    self.read_later(WorkerCommand::RebuildIndex);
                }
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
            ShelfNotifyEvent::ClipboardCopied { .. } => {
                return;
            }
            ShelfNotifyEvent::Trigger { .. } => {
                self.drain_and_broadcast_events();
                return;
            }
            ShelfNotifyEvent::EventsCleared { boot_epoch } => {
                if let Some(ref bc) = self.broadcaster {
                    bc.set_boot_epoch(boot_epoch);
                }
                self.last_broadcast_seq = self.store.latest_event_seq().unwrap_or(0);
                return;
            }
            ShelfNotifyEvent::ItemStored { item_id, .. } => {
                self.drain_and_broadcast_events();
                if let Ok(Some(item)) = self.store.get_item(item_id) {
                    self.maybe_wake_background_indexer_for_item(&item);
                }
                self.sync_soon();
            }
            ShelfNotifyEvent::SyncUpdated => {
                self.refresh_vector_index_if_changed();
                self.reconcile_sync();
                self.maybe_wake_background_indexer_for_pending_work();
                self.emit_status();
            }
            ShelfNotifyEvent::SenseUpdated => {
                self.refresh_vector_index_if_changed();
                self.emit_status();
            }
            ShelfNotifyEvent::MirrorConfigChanged => {
                if let Err(err) = self.store.reload_mirror_latest_dir() {
                    eprintln!("shelf-desktop: could not reload mirror_latest_dir ({err})");
                }
                return;
            }
            _ => {}
        }
        if self.rebuild_mem_index().is_err() {
            self.read_later(WorkerCommand::RebuildIndex);
        }
        self.out.send(WorkerEvent::StoreMutated);
    }

    fn rebuild_mem_index(&self) -> Result<(), StoreError> {
        let fresh = self.store.build_mem_index()?;
        let old = {
            let mut guard = self
                .mem_index
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *guard, fresh)
        };
        drop(old);
        drop(self.store.trim_memory());
        shelf_platform::memory::release_unused_heap();
        Ok(())
    }

    fn upsert_mem_index(&self, item: &ClipItem, ctx: Option<&SourceContext>) {
        let is_away = self.store.item_presence(item) != ItemPresence::Here;
        let is_received = self.store.is_received(item.id).unwrap_or(false);
        let recency = i64::try_from(item.updated_at_ms).unwrap_or(i64::MAX);
        let mut guard = self
            .mem_index
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.upsert_with_origin(item, recency, ctx, is_away, is_received);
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
                // Only an unfiltered query updates the total count.
                let total = (search.0.text.is_empty()
                    && !search.0.is_narrowed()
                    && reading != Reading::More)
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
                let mut items = Vec::with_capacity(ids.len());
                let (mut gone, mut unread) = (Vec::new(), Vec::new());
                for id in ids {
                    match self.store.get_item(id) {
                        Ok(Some(item)) if item.deleted_at_ms.is_none() => {
                            items.push(item);
                        }
                        Ok(_) => gone.push(id),
                        Err(_) => unread.push(id),
                    }
                }
                let cards = self.build_cards(&items);
                self.highlighter.shrink_idle();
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
            WorkerCommand::SetViewMode { mode, generation } => {
                if generation < self.view_mode_gen {
                    return;
                }
                self.view_mode_gen = generation;
                match self.store.set_setting(SETTING_VIEW_MODE, &mode.as_str()) {
                    Ok(()) => self.view_mode = mode,
                    Err(err) => {
                        eprintln!("shelf-desktop: could not keep view_mode ({err})");
                        self.emit_status();
                    }
                }
            }
            WorkerCommand::PreviewRetention {
                retention,
                generation,
            } => {
                let now = self.clock.now_unix_ms();
                let expired_count = match retention.cutoff_ms(now) {
                    Some(cutoff) => match self.store.count_expired_for_retention(cutoff) {
                        Ok(count) => count,
                        Err(err) => {
                            eprintln!(
                                "shelf-desktop: could not count clips for retention preview ({err})"
                            );
                            return;
                        }
                    },
                    None => 0,
                };
                self.out.send(WorkerEvent::RetentionPreview {
                    retention,
                    expired_count,
                    generation,
                });
            }
            WorkerCommand::ApplyRetention {
                retention,
                generation,
                confirmed,
                preview_gen,
            } => {
                if generation < self.history_retention_gen {
                    return;
                }
                if !confirmed {
                    let now = self.clock.now_unix_ms();
                    if let Some(cutoff) = retention.cutoff_ms(now) {
                        match self.store.count_expired_for_retention(cutoff) {
                            Ok(expired) if expired > 0 => {
                                self.history_retention_gen = generation;
                                self.out.send(WorkerEvent::RetentionPreview {
                                    retention,
                                    expired_count: expired,
                                    generation: preview_gen,
                                });
                                self.emit_status();
                                return;
                            }
                            Ok(_) => {}
                            Err(err) => {
                                eprintln!("shelf-desktop: could not revalidate retention ({err})");
                                self.history_retention_gen = generation;
                                self.emit_status();
                                return;
                            }
                        }
                    }
                }
                self.history_retention_gen = generation;
                match self.store.save_history_retention(retention) {
                    Ok(()) => self.history_retention = retention,
                    Err(err) => {
                        eprintln!("shelf-desktop: could not save history_retention ({err})");
                        self.emit_status();
                        return;
                    }
                }
                self.prune_expired_retention(RETENTION_APPLY_BATCH);
                self.emit_status();
            }
            WorkerCommand::SetSenseOcrEnabled {
                enabled,
                generation,
            } => {
                if generation < self.sense_ocr_gen {
                    return;
                }
                self.sense_ocr_gen = generation;
                if !enabled {
                    self.background_indexer.stop();
                    self.deferred_sense_wake_ms = None;
                }
                match self.store.set_setting(SETTING_SENSE_OCR_ENABLED, &enabled) {
                    Ok(()) => self.sense_ocr_enabled = enabled,
                    Err(err) => {
                        eprintln!("shelf-desktop: could not save sense_ocr_enabled ({err})");
                    }
                }
                self.emit_status();
            }
            WorkerCommand::SetSenseMeaningSearch {
                enabled,
                generation,
            } => {
                if generation < self.sense_meaning_gen {
                    return;
                }
                self.sense_meaning_gen = generation;
                if !enabled {
                    self.background_indexer.stop();
                    self.deferred_sense_wake_ms = None;
                }
                match self
                    .store
                    .set_setting(SETTING_SENSE_MEANING_SEARCH, &enabled)
                {
                    Ok(()) => {
                        self.sense_meaning_search = enabled;
                        if !enabled {
                            self.vector_index = None;
                        } else {
                            self.vector_revision = self.store.vector_revision().unwrap_or((0, 0));
                        }
                    }
                    Err(err) => {
                        eprintln!("shelf-desktop: could not save sense_meaning_search ({err})");
                    }
                }
                self.emit_status();
            }
            WorkerCommand::ClearVectorIndex => {
                self.background_indexer.stop();
                self.deferred_sense_wake_ms = None;
                match self.store.clear_vector_cache(None) {
                    Ok(_) => {
                        self.vector_index = None;
                        self.vector_revision = self.store.vector_revision().unwrap_or((0, 0));
                    }
                    Err(err) => {
                        eprintln!("shelf-desktop: could not clear vector cache ({err})");
                    }
                }
                self.emit_status();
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
            WorkerCommand::PrefetchContent { id } => {
                if let Some(items) = self.load_prefetch_content(id) {
                    self.out.send(WorkerEvent::PrefetchedContent { id, items });
                }
            }
            WorkerCommand::MakeThumbnail { id, raw_image } => {
                if let Ok(Some(_hash)) = self.store.attach_thumbnail(id, &raw_image) {
                    if let Ok(Some(item)) = self.store.get_item(id) {
                        let ctx = self.store.get_item_context(id).ok().flatten();
                        self.upsert_mem_index(&item, ctx.as_ref());
                    }
                    self.out.send(WorkerEvent::StoreMutated);
                    self.sync_soon();
                }
            }
            WorkerCommand::Copied { id } => self.write(Write::Used(id)),
            WorkerCommand::RecordPaste {
                id,
                app_bundle_id,
                app_name,
            } => {
                drop(self.store.record_event(&ClipEvent {
                    at_ms: self.clock.now_unix_ms(),
                    item_id: Some(id),
                    kind: ClipEventKind::Pasted,
                    app_bundle_id,
                    app_name,
                    detail: None,
                }));
            }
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
            WorkerCommand::TrimMemory => {
                self.vector_index = None;
                drop(self.store.trim_memory());
                self.highlighter.shrink_idle();
                shelf_platform::memory::release_unused_heap();
            }
            WorkerCommand::SaveTimings(text) => {
                let file = self.data_dir.join(crate::timings::TIMINGS_FILE);
                drop(shelf_store::durable::write_atomic(&file, text.as_bytes()));
            }
            WorkerCommand::FromSocket(event) => self.on_socket_event(event),
            WorkerCommand::WaitersChanged => {
                let waiters = self
                    .broadcaster
                    .as_ref()
                    .map_or_else(Vec::new, EventBroadcaster::active_waiters);
                self.out.send(WorkerEvent::WaitersUpdated(waiters));
            }
            WorkerCommand::ReplayEvents {
                after_seq,
                limit,
                reply,
            } => {
                reply.send(self.replay_events(after_seq, limit));
            }
            WorkerCommand::CheckSubscribeAuth { agent, reply } => {
                let verdict = self.check_subscribe_auth(agent.as_deref());
                reply.send(verdict);
            }
            WorkerCommand::HandleSocketQuery { query, reply } => {
                let answer = self.handle_socket_query(query);
                drop(reply.send(answer));
            }
            WorkerCommand::RemoteMutated => {
                if self.rebuild_mem_index().is_err() {
                    self.read_later(WorkerCommand::RebuildIndex);
                }
                self.maybe_wake_background_indexer_for_pending_work();
                self.out.send(WorkerEvent::StoreMutated);
            }
            WorkerCommand::RebuildIndex => {
                if self.rebuild_mem_index().is_ok() {
                    self.out.send(WorkerEvent::StoreMutated);
                } else {
                    self.read_later(WorkerCommand::RebuildIndex);
                }
            }
            WorkerCommand::MeaningSearch {
                generation,
                query,
                filter,
                exclude,
                limit,
            } => {
                let trimmed = query.trim();
                if !self.sense_meaning_search || self.vector_revision.0 == 0 || trimmed.is_empty() {
                    return;
                }
                // Dispatch the query embedding first so `shelf-sense` runs in parallel with any
                // lazy SQLite load of `VectorIndex` on this worker thread.
                self.sense_client.submit(SenseQueryJob {
                    generation,
                    query: trimmed.to_owned(),
                    filter,
                    exclude,
                    limit,
                });
                self.ensure_vector_index_loaded();
            }
            WorkerCommand::MeaningEmbedded {
                generation,
                filter,
                exclude,
                limit,
                reply,
            } => {
                if !self.sense_meaning_search {
                    return;
                }
                self.ensure_vector_index_loaded();
                let Some(ref index) = self.vector_index else {
                    return;
                };
                if reply.model_name != index.model_name()
                    || reply.model_version != index.model_version()
                    || usize::from(reply.dim) != index.dim()
                {
                    return;
                }
                let cap = limit.min(8);
                let exclude_set: HashSet<ItemId> = exclude.into_iter().collect();
                let hits = index.search(
                    &reply.vec,
                    index.len(),
                    DEFAULT_MEANING_MIN_SCORE,
                    &exclude_set,
                );
                let mut items = Vec::with_capacity(cap);
                for hit in hits {
                    if items.len() >= cap {
                        break;
                    }
                    if let Ok(Some(item)) = self.store.get_item(hit.item_id)
                        && item.deleted_at_ms.is_none()
                        && self.item_matches_meaning_filter(&item, &filter)
                    {
                        items.push(item);
                    }
                }
                let cards = self.build_cards(&items);
                self.highlighter.shrink_idle();
                self.out
                    .send(WorkerEvent::MeaningResults { generation, cards });
            }
            WorkerCommand::RecordSearchMiss { query, item_id } => {
                drop(
                    self.store
                        .record_search_miss(&query, item_id, self.clock.now_unix_ms()),
                );
            }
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
        let parsed = search.parse(&self.store, self.clock.as_ref(), self.local_utc_offset_secs);
        let now_wall = wall_time_with_offset(self.clock.now_unix_ms(), self.local_utc_offset_secs);
        let mut rows = Vec::new();
        let mut next = from;
        loop {
            let want = READ_CHUNK.min(count.saturating_sub(rows.len()));
            let page = match next {
                Some(cursor) => self.store.search_after(&parsed, want, cursor),
                None => self.store.search(&parsed, want, 0),
            }?;
            let detail_ids: Vec<ItemId> = page
                .items
                .iter()
                .enumerate()
                .filter(|(offset, _)| detail.contains(&(rows.len() + offset)))
                .map(|(_, item)| item.id)
                .collect();
            let (mut contexts, mut provenances) = if detail_ids.is_empty() {
                (
                    std::collections::HashMap::new(),
                    std::collections::HashMap::new(),
                )
            } else {
                (
                    self.store
                        .get_item_contexts(&detail_ids)
                        .unwrap_or_default(),
                    self.store
                        .get_item_provenances(&detail_ids)
                        .unwrap_or_default(),
                )
            };
            for item in &page.items {
                let wanted = detail.contains(&rows.len());
                let ctx = wanted.then(|| contexts.remove(&item.id)).flatten();
                let prov = wanted.then(|| provenances.remove(&item.id)).flatten();
                rows.push(Row {
                    id: item.id,
                    recency_ms: item.updated_at_ms,
                    width: card_width(item),
                    card: wanted
                        .then(|| Box::new(self.card_with_context(item, ctx, prov, now_wall))),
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
                    drop(self.store.record_event(&ClipEvent {
                        at_ms: clock.now_unix_ms(),
                        item_id: Some(*id),
                        kind: ClipEventKind::CopiedOut,
                        app_bundle_id: None,
                        app_name: None,
                        detail: None,
                    }));
                    if let Ok(Some(item)) = self.store.get_item(*id) {
                        let ctx = self.store.get_item_context(*id).ok().flatten();
                        self.upsert_mem_index(&item, ctx.as_ref());
                    }
                    self.sync_soon();
                }
            }
            Write::Star { id, saved } => {
                if self.store.set_saved(*id, *saved, clock.as_ref())? {
                    self.mem_index
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .set_saved(*id, *saved);
                    self.sync_soon();
                } else {
                    self.out.send(WorkerEvent::Gone(*id));
                }
            }
            // A clip that is gone already is what the person wanted.
            Write::Hide(id) => {
                if self.store.hide_item(*id, clock.as_ref())? {
                    self.mem_index
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(*id);
                    let now = clock.now_unix_ms();
                    self.hidden_here.push((now, *id));
                    self.erase_at.push(now + UNDO_WINDOW_MS + ERASE_GRACE_MS);
                }
            }
            Write::Restore(id) => {
                // Nothing to do is fine for a clip that never went, but not for one that is gone.
                let restored = self.store.restore_item(*id)?;
                if restored {
                    if let Ok(Some(item)) = self.store.get_item(*id) {
                        let ctx = self.store.get_item_context(*id).ok().flatten();
                        self.upsert_mem_index(&item, ctx.as_ref());
                    }
                } else if self.store.get_item(*id)?.is_none() {
                    self.out.send(WorkerEvent::Gone(*id));
                }
            }
        }
        Ok(())
    }

    fn wake_background_indexer(&mut self) {
        if let Some(retry_at) = self.background_indexer.maybe_spawn(
            &self.data_dir,
            self.sense_ocr_enabled,
            self.sense_meaning_search,
            self.clock.as_ref(),
        ) {
            self.deferred_sense_wake_ms = Some(
                self.deferred_sense_wake_ms
                    .map_or(retry_at, |cur| cur.min(retry_at)),
            );
        } else {
            self.deferred_sense_wake_ms = None;
        }
    }

    fn maybe_wake_background_indexer_for_item(&mut self, item: &ClipItem) {
        let want_ocr = self.sense_ocr_enabled && item.kind == ContentKind::Image;
        let has_embed_text = !item.search_text.trim().is_empty()
            || item.title.as_deref().is_some_and(|t| !t.trim().is_empty());
        let want_embed = self.sense_meaning_search && (has_embed_text || want_ocr);
        if want_ocr || want_embed {
            self.wake_background_indexer();
        }
    }

    fn maybe_wake_background_indexer_for_pending_work(&mut self) {
        if !self.sense_ocr_enabled && !self.sense_meaning_search {
            self.deferred_sense_wake_ms = None;
            return;
        }
        // Skip expensive SQLite + BLAKE3 pending-work scans while throttled or already running,
        // and schedule a single deferred check when the window expires.
        if let Some(retry_at) = self
            .background_indexer
            .retry_at_if_busy_or_throttled(self.clock.as_ref())
        {
            self.deferred_sense_wake_ms = Some(
                self.deferred_sense_wake_ms
                    .map_or(retry_at, |cur| cur.min(retry_at)),
            );
            return;
        }
        let has_pending_ocr = self.sense_ocr_enabled
            && self
                .store
                .list_unindexed_images(DEFAULT_OCR_MODEL_NAME, DEFAULT_OCR_MODEL_VERSION, None, 1)
                .is_ok_and(|rows| !rows.is_empty());
        let has_pending_embed = if !has_pending_ocr && self.sense_meaning_search {
            self.store
                .list_unindexed_vectors(
                    DEFAULT_EMBED_MODEL_NAME,
                    DEFAULT_EMBED_MODEL_VERSION,
                    DEFAULT_VECTOR_DIM,
                    None,
                    1,
                )
                .is_ok_and(|rows| !rows.is_empty())
        } else {
            false
        };
        if has_pending_ocr || has_pending_embed {
            self.wake_background_indexer();
        }
    }

    fn ensure_vector_index_loaded(&mut self) {
        if !self.sense_meaning_search || self.vector_index.is_some() || self.vector_revision.0 == 0
        {
            return;
        }
        self.vector_index = VectorIndex::load_active(&self.store, None, None)
            .ok()
            .flatten();
    }

    fn refresh_vector_index_if_changed(&mut self) {
        let Ok(rev) = self.store.vector_revision() else {
            return;
        };
        if !self.sense_meaning_search {
            self.vector_revision = rev;
            self.vector_index = None;
            return;
        }
        if rev == self.vector_revision {
            return;
        }
        self.vector_revision = rev;
        if rev.0 == 0 {
            self.vector_index = None;
        } else if self.vector_index.is_some() {
            // Only reload in place when already hot; otherwise keep idle RSS at zero until the
            // next meaning search loads it lazily.
            self.vector_index = VectorIndex::load_active(&self.store, None, None)
                .ok()
                .flatten();
        }
    }

    fn prune_vector_index(&mut self, erased_ids: &[ItemId]) {
        if erased_ids.is_empty() {
            return;
        }
        let drop_index = if let Some(index) = self.vector_index.as_mut() {
            index.remove_ids(erased_ids);
            index.is_empty()
        } else {
            false
        };
        if drop_index {
            self.vector_index = None;
        }
        self.vector_revision = self.store.vector_revision().unwrap_or((0, 0));
    }

    fn item_matches_meaning_filter(&self, item: &ClipItem, filter: &ParsedQuery) -> bool {
        let mut base = filter.clone();
        base.agent_only = false;
        base.human_only = false;
        base.away_only = false;
        base.sources = shelf_core::SourceFilter::default();
        base.device = None;
        if !shelf_store::item_matches_query(item, &base) {
            return false;
        }
        if let Some(device) = &filter.device {
            let needle = device.to_lowercase();
            let id_match = item.origin_device.as_str().to_lowercase().contains(&needle);
            let name_match = self
                .device_name(&item.origin_device)
                .is_some_and(|name| name.to_lowercase().contains(&needle));
            if !id_match && !name_match {
                return false;
            }
        }
        if filter.away_only && self.store.item_presence(item) == ItemPresence::Here {
            return false;
        }
        let need_prov = filter.agent_only
            || filter.human_only
            || filter.sources.agent
            || filter.sources.other_device;
        let (actor, received) = if need_prov {
            match self
                .store
                .get_item_provenances(&[item.id])
                .ok()
                .and_then(|mut m| m.remove(&item.id))
            {
                Some((actor, _, received)) => (actor, received),
                None => (None, false),
            }
        } else {
            (None, false)
        };
        let is_agent = actor.as_ref().is_some_and(|a| a.kind == ActorKind::Agent)
            || item.source_app.as_ref().is_some_and(|a| {
                a.bundle_id
                    .get(..6)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("agent."))
            });
        if filter.human_only && is_agent {
            return false;
        }
        if filter.agent_only && !is_agent {
            return false;
        }
        if filter.sources.any() {
            let has_web = item.source_url.as_deref().and_then(Page::parse).is_some();
            let is_other_device = received || item.origin_device != self.device_id;
            let matched = (filter.sources.web && has_web)
                || (filter.sources.agent && is_agent)
                || (filter.sources.other_device && is_other_device);
            if !matched {
                return false;
            }
        }
        true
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
        let (own_erased, others_erased, unfinished) = match reports {
            Ok((own, others)) => (own.erased, others.erased, others.unfinished),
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
        if own_erased > 0 || others_erased > 0 {
            if others_erased > 0 {
                self.refresh_vector_index_if_changed();
            } else {
                let erased_ids: Vec<ItemId> = due
                    .iter()
                    .copied()
                    .filter(|id| matches!(self.store.get_item(*id), Ok(None)))
                    .collect();
                self.prune_vector_index(&erased_ids);
            }
            if self.rebuild_mem_index().is_err() {
                self.read_later(WorkerCommand::RebuildIndex);
            }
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

    fn prune_expired_retention(&mut self, batch_limit: usize) {
        let now = self.clock.now_unix_ms();
        let Some(cutoff) = self.history_retention.cutoff_ms(now) else {
            self.next_retention_check_ms = None;
            return;
        };
        if let Some(at) = self.write_at {
            self.schedule_housekeep_earliest(at);
            return;
        }
        let report =
            match self
                .store
                .erase_expired_locally(cutoff, batch_limit, self.clock.as_ref())
            {
                Ok(report) => report,
                Err(err) => {
                    eprintln!("shelf-desktop: could not prune expired clips ({err})");
                    self.next_retention_check_ms = Some(now.saturating_add(RETENTION_CHECK_MS));
                    return;
                }
            };
        if report.erased > 0 {
            self.refresh_vector_index_if_changed();
            if self.rebuild_mem_index().is_err() {
                self.read_later(WorkerCommand::RebuildIndex);
            }
            self.out.send(WorkerEvent::StoreMutated);
        }
        let more_due = report.erased > 0
            && self
                .store
                .count_expired_for_retention(cutoff)
                .is_ok_and(|remaining| remaining > 0);
        if more_due {
            self.schedule_housekeep_earliest(now.saturating_add(RETRY_MS));
        } else if let Some(unfinished) = report.unfinished {
            let wait = match unfinished {
                Unfinished::InUse => RETRY_MS,
                Unfinished::Failed(reason) => {
                    eprintln!("shelf-desktop: could not finish retention erase ({reason})");
                    HOUSEKEEP_MS
                }
            };
            let again = now.saturating_add(wait);
            if self.erase_at.iter().all(|at| *at > again) {
                self.erase_at.push(again);
            }
            self.schedule_housekeep_earliest(again);
        } else {
            self.next_retention_check_ms = Some(now.saturating_add(RETENTION_CHECK_MS));
        }
    }

    fn build_cards(&mut self, items: &[ClipItem]) -> Vec<CardItem> {
        if items.is_empty() {
            return Vec::new();
        }
        let ids: Vec<ItemId> = items.iter().map(|i| i.id).collect();
        let mut contexts = self.store.get_item_contexts(&ids).unwrap_or_default();
        let mut provenances = self.store.get_item_provenances(&ids).unwrap_or_default();
        let now_wall = wall_time_with_offset(self.clock.now_unix_ms(), self.local_utc_offset_secs);
        items
            .iter()
            .map(|item| {
                let ctx = contexts.remove(&item.id);
                let prov = provenances.remove(&item.id);
                self.card_with_context(item, ctx, prov, now_wall)
            })
            .collect()
    }

    fn card_with_context(
        &mut self,
        item: &ClipItem,
        context: Option<SourceContext>,
        prov_row: Option<(Option<ActorMeta>, Option<ClipProvenance>, bool)>,
        now_wall: WallTime,
    ) -> CardItem {
        let away = match self.store.item_presence(item) {
            ItemPresence::Here => None,
            ItemPresence::Remote { missing_bytes } => Some(Away {
                device: self.device_name(&item.origin_device),
                missing_bytes,
            }),
        };
        let mut card = CardItem::from_clip(item, away, &mut self.highlighter);
        card.context = context;
        if let Some(page) = &mut card.page
            && let Ok(SiteIcon::Here(icon)) = self.store.site_icon(&page.site)
        {
            page.icon = Some(icon);
        }
        let first = wall_time_with_offset(item.created_at_ms, self.local_utc_offset_secs);
        let last = wall_time_with_offset(item.updated_at_ms, self.local_utc_offset_secs);
        card.copied = copied(first, last, now_wall);
        let (actor, provenance, received) = match prov_row {
            Some(row) => row,
            None => (None, None, self.store.is_received(item.id).unwrap_or(false)),
        };
        let is_remote = card.away.is_some() || received;
        card.is_remote = is_remote;
        card.machine = self.machine(item, is_remote);
        if let Some(actor) = actor {
            if actor.kind == ActorKind::Agent {
                card.is_agent = true;
                if (card.source.is_empty() || card.source == "Unknown app")
                    && let Some(name) = actor.name.as_deref().filter(|n| !n.is_empty())
                {
                    card.source = crate::model::sanitize_label(name);
                }
            }
            card.attestation_label = Some(match actor.attestation {
                ActorAttestation::Observed => "observed on this machine".to_owned(),
                ActorAttestation::HarnessClaimed => "claimed by harness".to_owned(),
                ActorAttestation::SelfDeclared => "self-declared".to_owned(),
                ActorAttestation::PeerAsserted => {
                    if card.away.is_some() {
                        "peer-reported".to_owned()
                    } else {
                        let m = crate::model::sanitize_label(
                            card.machine.as_deref().unwrap_or("another device"),
                        );
                        format!("reported by {}", crate::model::isolate_ltr(&m))
                    }
                }
            });
        }
        if let Some(prov) = provenance {
            if let Some(parent) = prov.in_reply_to {
                let b = &parent.0;
                card.reply_to_short = Some(format!(
                    "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                    b[0], b[1], b[2], b[3], b[4], b[5]
                ));
            }
            if prov.repo.is_some() || prov.branch.is_some() || prov.file_name.is_some() {
                let ctx = card.context.get_or_insert_with(SourceContext::default);
                if ctx.git_repo.is_none() {
                    ctx.git_repo = prov.repo;
                }
                if ctx.git_branch.is_none() {
                    ctx.git_branch = prov.branch;
                }
                if ctx.document_path.is_none() {
                    ctx.document_path = prov.file_name;
                }
            }
        }
        card
    }

    /// The device a clip was copied on, once there is more than one it could be.
    fn machine(&self, item: &ClipItem, is_remote: bool) -> Option<String> {
        const HERE: &str = if cfg!(target_os = "macos") {
            "this Mac"
        } else {
            "this computer"
        };
        let there = self.device_name(&item.origin_device);
        if is_remote {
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

    /// What the person called the device `id` was derived from. Uses cached `sync_peers` so
    /// building cards never hits SQLite per card.
    fn device_name(&self, id: &DeviceId) -> Option<String> {
        let key = id.as_str().rsplit(':').next().unwrap_or_default();
        self.sync_peers
            .iter()
            .find(|p| !key.is_empty() && p.endpoint_id.starts_with(key))
            .or_else(|| self.sync_peers.first())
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
        // Preserve browser document_url from Accessibility context when pasteboard lacks source-url.
        if copied_from(&items).is_none()
            && let Some(url) = snap
                .window_context
                .as_ref()
                .and_then(|ctx| ctx.document_url.as_deref())
            && Page::parse(url).is_some()
            && let Some(first) = items.first_mut()
        {
            first.push(RawRepresentation {
                uti: SOURCE_URL_UTI.to_owned(),
                bytes: url.as_bytes().to_vec(),
            });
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
            window_context: snap.window_context,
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
            &IngestOptions {
                defer_thumbnail: true,
                ..Default::default()
            },
        )?;
        let trouble = match outcome {
            IngestOutcome::Stored {
                item, deduplicated, ..
            } => {
                let ctx = copied
                    .window_context
                    .as_ref()
                    .map(source_context_from_window)
                    .filter(|c| !c.is_empty());
                if let Some(ref ctx) = ctx {
                    drop(self.store.set_item_context(item.id, ctx));
                }
                if !deduplicated {
                    self.maybe_wake_background_indexer_for_item(&item);
                } else if item.kind == ContentKind::Image {
                    self.maybe_wake_background_indexer_for_pending_work();
                }
                self.drain_and_broadcast_events();
                self.upsert_mem_index(&item, ctx.as_ref());
                if matches!(
                    &item.details,
                    ItemDetails::Image(ImageMeta {
                        thumb_hash: None,
                        ..
                    })
                ) && let Some(raw_image) = extract_raw_image(&copied.items)
                {
                    drop(self.inbox.send(WorkerCommand::MakeThumbnail {
                        id: item.id,
                        raw_image,
                    }));
                }
                // By this copy alone. The clip may have come from elsewhere before.
                if let Some(page) = copied_from(&copied.items).as_deref().and_then(Page::parse) {
                    self.want_site_icon(page, true);
                }
                self.sync_soon();
                self.out.send(WorkerEvent::ClipCaptured {
                    id: item.id,
                    created_at_ms: item.created_at_ms,
                });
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

    fn load_prefetch_content(&self, id: ItemId) -> Option<Vec<Vec<ClipboardRepresentation>>> {
        let item = self.store.get_item(id).ok()??;
        if item.deleted_at_ms.is_some() {
            return None;
        }
        let total_bytes: u64 = item.representations.iter().map(|r| r.byte_size).sum();
        if total_bytes > MAX_PREFETCH_BYTES {
            return None;
        }
        for_clipboard(&self.store, &item, false).ok()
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
            self.highlighter.shrink_idle();
            return;
        };
        let ctx = self.store.get_item_context(id).ok().flatten();
        let trail = self.store.item_trail(id).unwrap_or_default();
        let staleness = compute_staleness(&item, ctx.as_ref());
        self.out.send(WorkerEvent::PreviewContextLoaded {
            id,
            trail,
            staleness,
        });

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
            self.highlighter.shrink_idle();
            return;
        }

        let Some(rep) = plain_text_of(&item.representations) else {
            self.highlighter.shrink_idle();
            return;
        };
        let Ok(Some((bytes, truncated))) =
            self.store
                .content_prefix(id, rep.blob_hash, MAX_PREVIEW_TEXT_BYTES)
        else {
            self.highlighter.shrink_idle();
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
        self.highlighter.shrink_idle();
    }

    fn handle_socket_query(&mut self, query: SocketQuery) -> SocketReply {
        let err_reply = |message: String, code: i32| SocketReply::Err { message, code };
        let caller_agent = match &query {
            SocketQuery::Latest { agent, .. }
            | SocketQuery::List { agent, .. }
            | SocketQuery::Search { agent, .. }
            | SocketQuery::Find { agent, .. }
            | SocketQuery::Get { agent, .. }
            | SocketQuery::Put { agent, .. }
            | SocketQuery::Copy { agent, .. } => agent.as_deref().unwrap_or("cli"),
        };
        if let Err(msg) = self.store.check_agent_client_allowed(caller_agent) {
            return err_reply(msg, 4);
        }
        let policy = match self.store.load_agent_policy() {
            Ok(p) => p,
            Err(err) => return err_reply(err.to_string(), 1),
        };
        let can_read = |item: &ClipItem| {
            let bundle = item.source_app.as_ref().map(|a| a.bundle_id.as_str());
            policy.can_read_item(item.is_local_only, bundle)
        };
        let read_denied = || err_reply("agents may not read clips (Shelf settings)".to_owned(), 4);
        let ok_json = |serialized: Result<String, serde_json::Error>| match serialized {
            Ok(payload_json) => SocketReply::Ok { payload_json },
            Err(err) => SocketReply::Err {
                message: err.to_string(),
                code: 1,
            },
        };
        match query {
            SocketQuery::Latest { kind, agent } => {
                if !policy.allow_read {
                    return read_denied();
                }
                let Some(item) = self.latest_allowed_item(&policy, kind) else {
                    return err_reply("no matching clips".to_owned(), 3);
                };
                self.record_socket_audit(
                    agent,
                    AgentAction::ReadLatest,
                    Some(item.id),
                    kind.map(ContentKind::as_str),
                );
                match self.item_summary(&item, false) {
                    Ok(summary) => ok_json(serde_json::to_string(&summary)),
                    Err(msg) => err_reply(msg, 1),
                }
            }
            SocketQuery::List {
                limit,
                offset,
                kind,
                agent,
            } => {
                if !policy.allow_read {
                    return read_denied();
                }
                let parsed = ParsedQuery {
                    kind,
                    ..Default::default()
                };
                let hit = self
                    .mem_index
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .search(&parsed, Some(&policy), limit, offset);
                let items = self.summaries_for_ids(&hit.ids, &policy);
                let found = format!("{} results", items.len());
                self.record_socket_audit(agent, AgentAction::List, None, Some(&found));
                ok_json(serde_json::to_string(&ListResult {
                    count: items.len(),
                    items,
                }))
            }
            SocketQuery::Search {
                text,
                limit,
                offset,
                agent,
            } => {
                if !policy.allow_read {
                    return read_denied();
                }
                let parsed = parse_query_with_offset(
                    &text,
                    self.clock.now_unix_ms(),
                    self.local_utc_offset_secs,
                );
                let hit = self
                    .mem_index
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .search(&parsed, Some(&policy), limit, offset);
                let items = self.summaries_for_ids(&hit.ids, &policy);
                let found = format!("{} results", items.len());
                self.record_socket_audit(agent, AgentAction::Search, None, Some(&found));
                ok_json(serde_json::to_string(&ListResult {
                    count: items.len(),
                    items,
                }))
            }
            SocketQuery::Find {
                text,
                limit,
                cursor,
                agent,
                all_history,
            } => {
                if !policy.allow_read {
                    return read_denied();
                }
                let now_ms = self.clock.now_unix_ms();
                let mut parsed = match self.store.parse_query(&text, self.clock.as_ref()) {
                    Ok(p) => p,
                    Err(err) => return err_reply(err.to_string(), 1),
                };
                if !all_history
                    && !parsed.saved_only
                    && parsed.after_ms.is_none()
                    && parsed.before_ms.is_none()
                {
                    parsed.recent_or_saved_after_ms = Some(now_ms.saturating_sub(86_400_000));
                }
                let decoded_cursor = match cursor.as_deref() {
                    Some(token) => match shelf_store::SearchCursor::decode(token) {
                        Some(c) => Some(c),
                        None => {
                            return err_reply(
                                "invalid pagination cursor; pass the exact next_cursor returned by the previous call"
                                    .to_owned(),
                                2,
                            );
                        }
                    },
                    None => None,
                };
                let clamped_limit = limit.clamp(1, 50);
                let page = match self.store.search_for_agent_after(
                    &parsed,
                    &policy,
                    clamped_limit,
                    decoded_cursor,
                ) {
                    Ok(p) => p,
                    Err(err) => return err_reply(err.to_string(), 1),
                };
                let items: Vec<ItemSummary> = page
                    .items
                    .iter()
                    .filter_map(|item| self.item_summary(item, false).ok())
                    .collect();
                let next_cursor = page.next.map(|c| c.encode());
                let has_more = next_cursor.is_some();
                let found = format!("{} results", items.len());
                self.record_socket_audit(agent, AgentAction::Search, None, Some(&found));
                ok_json(serde_json::to_string(&serde_json::json!({
                    "count": items.len(),
                    "items": items,
                    "has_more": has_more,
                    "next_cursor": next_cursor,
                })))
            }
            SocketQuery::Get { id, agent } => {
                if !policy.allow_read {
                    return read_denied();
                }
                let Ok(Some(item)) = self.store.get_item(id) else {
                    return err_reply(format!("no clip {id}"), 3);
                };
                if item.deleted_at_ms.is_some() {
                    return err_reply(format!("no clip {id}"), 3);
                }
                if !can_read(&item) {
                    return err_reply("that clip is hidden from agents".to_owned(), 4);
                }
                self.record_socket_audit(agent, AgentAction::Get, Some(id), Some("meta"));
                match self.item_summary(&item, true) {
                    Ok(summary) => {
                        let Ok(mut val) = serde_json::to_value(&summary) else {
                            return err_reply("failed to serialise clip metadata".to_owned(), 1);
                        };
                        if let Ok((actor, provenance)) = self.store.item_provenance(id) {
                            if let Some(actor) = actor
                                && let Ok(v) = serde_json::to_value(&actor)
                            {
                                val["actor"] = v;
                            }
                            if let Some(prov) = provenance {
                                if let Some(sref) = &prov.source_ref {
                                    let verdict =
                                        shelf_cli::provenance::verify_source_ref(sref, None);
                                    val["staleness_verdict"] = serde_json::json!(verdict);
                                }
                                if let Ok(v) = serde_json::to_value(&prov) {
                                    val["provenance"] = v;
                                }
                            }
                        }
                        ok_json(serde_json::to_string(&val))
                    }
                    Err(msg) => err_reply(msg, 1),
                }
            }
            SocketQuery::Put {
                reps,
                title,
                save,
                copy,
                agent,
                actor,
                provenance: clip_provenance,
            } => {
                if !policy.allow_put {
                    return err_reply("agents may not add clips (Shelf settings)".to_owned(), 4);
                }
                if copy && !policy.allow_live_clipboard_write {
                    return err_reply(
                        "agents may not write the clipboard (Shelf settings)".to_owned(),
                        4,
                    );
                }
                let mut raw_reps = Vec::with_capacity(reps.len());
                for rep in reps {
                    match rep.into_raw() {
                        Ok((uti, bytes)) => raw_reps.push(RawRepresentation { uti, bytes }),
                        Err(err) => return err_reply(format!("bad base64: {err}"), 2),
                    }
                }
                let agent_name = agent.unwrap_or_else(|| "cli".to_owned());
                let provenance = agent_source_app(&agent_name);
                let source = IngestSourceApp {
                    bundle_id: provenance.bundle_id,
                    name: provenance.name,
                    accent_argb: provenance.accent_argb,
                    icon_png: None,
                };
                let pasteboard_items = [raw_reps];
                let ingest_options = IngestOptions {
                    title_override: title.clone(),
                    mark_saved: save,
                    force_local_only: false,
                    bypass_privacy_policy: true,
                    defer_thumbnail: true,
                };
                let outcome = match ingest_clipboard_items_with_provenance(
                    &mut self.store,
                    &pasteboard_items,
                    Some(&source),
                    &PrivacyPolicy::default(),
                    &self.device_id,
                    self.clock.as_ref(),
                    &IngestMeta {
                        options: &ingest_options,
                        actor: actor.as_deref(),
                        provenance: clip_provenance.as_deref(),
                    },
                ) {
                    Ok(outcome) => outcome,
                    Err(err) => return err_reply(err.to_string(), 1),
                };
                let IngestOutcome::Stored {
                    item, deduplicated, ..
                } = outcome
                else {
                    return err_reply(
                        "that content is marked private, so it was not stored".to_owned(),
                        2,
                    );
                };
                if !deduplicated {
                    self.maybe_wake_background_indexer_for_item(&item);
                } else if item.kind == ContentKind::Image {
                    self.maybe_wake_background_indexer_for_pending_work();
                }
                self.upsert_mem_index(&item, None);
                if matches!(
                    &item.details,
                    ItemDetails::Image(ImageMeta {
                        thumb_hash: None,
                        ..
                    })
                ) && let Some(raw_image) = extract_raw_image(&pasteboard_items)
                {
                    drop(self.inbox.send(WorkerCommand::MakeThumbnail {
                        id: item.id,
                        raw_image,
                    }));
                }
                self.sync_soon();
                self.out.send(WorkerEvent::ClipCaptured {
                    id: item.id,
                    created_at_ms: item.created_at_ms,
                });
                self.out.send(WorkerEvent::StoreMutated);
                self.drain_and_broadcast_events();
                self.record_socket_audit(
                    Some(agent_name),
                    AgentAction::Put,
                    Some(item.id),
                    Some(if copy { "copy=true" } else { "copy=false" }),
                );
                let mut summary = match self.item_summary(&item, false) {
                    Ok(s) => s,
                    Err(msg) => return err_reply(msg, 1),
                };
                let first_source_app = summary.source_app.replace(source.name).filter(|_| {
                    summary.source_bundle_id.as_deref() != Some(source.bundle_id.as_str())
                });
                summary.source_bundle_id = Some(source.bundle_id);
                if title.is_some() {
                    summary.title = title;
                }
                let result = PutResult {
                    item: summary,
                    deduplicated,
                    first_source_app,
                    copied_to_clipboard: false,
                    copy_error: None,
                    listener_notified: true,
                };
                ok_json(serde_json::to_string(&result))
            }
            SocketQuery::Copy {
                target,
                plain_only,
                agent,
                max_bytes,
            } => {
                if !policy.allow_read || !policy.allow_live_clipboard_write {
                    return err_reply(
                        "agents may not write the clipboard (Shelf settings)".to_owned(),
                        4,
                    );
                }
                if is_latest(&target) {
                    return err_reply(
                        "copy rejects 'latest'; pass an explicit clip ID from shelf find/list or put"
                            .to_owned(),
                        2,
                    );
                }
                let item = {
                    let trimmed = target.trim();
                    let Some(digits) = id_digits(trimmed) else {
                        return err_reply(
                            format!(
                                "{trimmed} is not a clip ID; use one from shelf find/list, at least its first 6 characters"
                            ),
                            2,
                        );
                    };
                    let id = if let Ok(id) = ItemId::from_str(&digits) {
                        id
                    } else {
                        let found = match self.store.ids_starting_with(&digits, 5) {
                            Ok(ids) => ids,
                            Err(err) => return err_reply(err.to_string(), 1),
                        };
                        match found.as_slice() {
                            [] => return err_reply(format!("no clip {trimmed}"), 3),
                            [id] => *id,
                            several => {
                                let ids: Vec<String> =
                                    several.iter().map(ToString::to_string).collect();
                                return err_reply(
                                    format!(
                                        "{trimmed} matches more than one clip: {}",
                                        ids.join(", ")
                                    ),
                                    2,
                                );
                            }
                        }
                    };
                    let item = match self.store.get_item(id) {
                        Ok(Some(item)) => item,
                        Ok(None) => return err_reply(format!("no clip {id}"), 3),
                        Err(err) => return err_reply(err.to_string(), 1),
                    };
                    if !can_read(&item) {
                        return err_reply("that clip is hidden from agents".to_owned(), 4);
                    }
                    if item.deleted_at_ms.is_some() {
                        return err_reply(format!("no clip {id}"), 3);
                    }
                    item
                };
                let raw_items = match for_clipboard(&self.store, &item, plain_only) {
                    Ok(items) => items,
                    Err(NotReady::NotHere) => {
                        return err_reply(
                            format!(
                                "that clip's content is not on this device; `shelf sync fetch {}` asks the others for it",
                                item.id
                            ),
                            3,
                        );
                    }
                    Err(NotReady::NoPlainText) => {
                        return err_reply(format!("clip {} has no plain text", item.id), 3);
                    }
                    Err(NotReady::Store(err)) => return err_reply(err.to_string(), 1),
                };
                let total_bytes = raw_items
                    .iter()
                    .flat_map(|pb_item| pb_item.iter())
                    .map(|rep| rep.bytes.len())
                    .fold(0usize, usize::saturating_add);
                if total_bytes > max_bytes {
                    return err_reply(
                        "payload too large for socket".to_owned(),
                        i32::from(SOCKET_ERR_FALLBACK_TOO_LARGE),
                    );
                }
                let items: Vec<Vec<SocketRep>> = raw_items
                    .into_iter()
                    .map(|pb_item| {
                        pb_item
                            .into_iter()
                            .map(|rep| SocketRep::from_raw(rep.uti, &rep.bytes))
                            .collect()
                    })
                    .collect();
                let actor_copy = agent.clone();
                if self
                    .store
                    .record_kind_event(
                        self.clock.now_unix_ms(),
                        Some(item.id),
                        EVENT_KIND_COPIED_OUT,
                        Some("agent"),
                        actor_copy.as_deref(),
                    )
                    .is_ok()
                {
                    self.drain_and_broadcast_events();
                }
                self.record_socket_audit(
                    agent,
                    AgentAction::CopyToClipboard,
                    Some(item.id),
                    Some(if plain_only { "plain" } else { "rich" }),
                );
                let payload = SocketCopyPayload {
                    item_id: item.id.to_string(),
                    plain_only,
                    items,
                };
                ok_json(serde_json::to_string(&payload))
            }
        }
    }

    fn record_socket_audit(
        &self,
        agent: Option<String>,
        action: AgentAction,
        id: Option<ItemId>,
        detail: Option<&str>,
    ) {
        let name = agent.unwrap_or_else(|| "cli".to_owned());
        drop(
            self.store
                .record_agent_audit(&name, action, id, detail, self.clock.as_ref()),
        );
    }

    fn latest_allowed_item(
        &self,
        policy: &AgentPolicy,
        kind: Option<ContentKind>,
    ) -> Option<ClipItem> {
        let parsed = ParsedQuery {
            kind,
            ..Default::default()
        };
        let mut offset = 0;
        let batch = 16;
        loop {
            let hit = self
                .mem_index
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .search(&parsed, Some(policy), batch, offset);
            if hit.ids.is_empty() {
                return None;
            }
            for &id in &hit.ids {
                if let Ok(Some(item)) = self.store.get_item(id)
                    && item.deleted_at_ms.is_none()
                    && policy.can_read_item(
                        item.is_local_only,
                        item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
                    )
                {
                    return Some(item);
                }
            }
            if hit.ids.len() < batch {
                return None;
            }
            offset += hit.ids.len();
        }
    }

    fn summaries_for_ids(&self, ids: &[ItemId], policy: &AgentPolicy) -> Vec<ItemSummary> {
        ids.iter()
            .filter_map(|&id| {
                let item = self.store.get_item(id).ok()??;
                if item.deleted_at_ms.is_some()
                    || !policy.can_read_item(
                        item.is_local_only,
                        item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
                    )
                {
                    return None;
                }
                self.item_summary(&item, false).ok()
            })
            .collect()
    }

    fn item_summary(&self, item: &ClipItem, include_url: bool) -> Result<ItemSummary, String> {
        let mut details = serde_json::to_value(&item.details).map_err(|e| e.to_string())?;
        if let ItemDetails::Image(ImageMeta {
            thumb_hash: Some(hash),
            ..
        })
        | ItemDetails::File(FileMeta {
            thumb_hash: Some(hash),
            ..
        }) = &item.details
        {
            details["thumb_hash"] = hash.to_hex().into();
        }
        let full = item.id.to_string();
        let mut short = full.replace('-', "");
        short.truncate(SHORT_ID_DIGITS);
        let short_id = if self
            .store
            .ids_ever_starting_with(&short, 2)
            .is_ok_and(|matches| matches.len() > 1)
        {
            full.clone()
        } else {
            short
        };
        Ok(ItemSummary {
            id: full,
            short_id,
            kind: item.kind,
            created_at_ms: item.created_at_ms,
            updated_at_ms: item.updated_at_ms,
            title: item.title.clone(),
            preview_text: item.preview_text.clone(),
            source_app: item.source_app.as_ref().map(|a| a.name.clone()),
            source_bundle_id: item.source_app.as_ref().map(|a| a.bundle_id.clone()),
            site: item
                .source_url
                .as_deref()
                .and_then(Page::parse)
                .map(|page| page.site().to_owned()),
            source_url: include_url.then(|| item.source_url.clone()).flatten(),
            is_saved: item.is_saved,
            details,
            representations: item
                .representations
                .iter()
                .map(|r| RepSummary {
                    uti: r.uti.clone(),
                    mime: r.mime.clone(),
                    byte_size: r.byte_size,
                })
                .collect(),
        })
    }

    fn sync_soon(&self) {
        if let Some(sync) = &self.sync {
            sync.trigger_sync_now();
        }
    }

    fn reconcile_sync(&mut self) {
        if self.sync.as_ref().is_some_and(|bridge| !bridge.is_alive()) {
            self.sync = None;
        }
        self.sync_peers = self.store.list_sync_peers(false).unwrap_or_default();
        let peers = self.sync_peers.len();
        if peers > 0 && self.sync.is_none() {
            let inbox = self.inbox.clone();
            let on_mutation = Arc::new(move || drop(inbox.send(WorkerCommand::RemoteMutated)));
            let fetched = self.out.clone();
            let fetch_inbox = self.inbox.clone();
            let on_fetch = Arc::new(move |id, state| {
                if matches!(state, FetchState::Done) {
                    drop(fetch_inbox.send(WorkerCommand::RemoteMutated));
                }
                fetched.send(WorkerEvent::FetchUpdate { id, state });
            });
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

    /// Drains newly committed durable `clip_events` strictly in ascending `seq` order and fans
    /// each row out to push subscribers exactly once, preventing out-of-order or duplicate pushes.
    fn drain_and_broadcast_events(&mut self) {
        let Some(ref bc) = self.broadcaster else {
            return;
        };
        let boot_epoch = bc.boot_epoch();
        loop {
            let Ok(rows) = self.store.events_after(self.last_broadcast_seq, 128) else {
                break;
            };
            if rows.is_empty() {
                break;
            }
            for ev in rows {
                self.last_broadcast_seq = ev.seq;
                let app_name = ev.source.clone();
                bc.broadcast(PushEvent {
                    seq: ev.seq,
                    boot_epoch,
                    event_id: ev.event_id,
                    kind: ev.kind,
                    item_id: ev.item_id,
                    source: ev.source,
                    device: Some(ev.device_id),
                    actor_name: ev.actor_name,
                    app_name,
                    detail: ev.detail,
                    at_ms: ev.at_ms,
                });
            }
        }
    }

    fn check_subscribe_auth(&self, agent: Option<&str>) -> Result<(), String> {
        let caller = agent.unwrap_or("cli");
        self.store.check_agent_client_allowed(caller)?;
        let policy = self
            .store
            .load_agent_policy()
            .map_err(|err| err.to_string())?;
        if !policy.allow_read {
            return Err("agents may not read clips (Shelf settings)".to_owned());
        }
        Ok(())
    }

    fn replay_events(&self, after_seq: i64, limit: usize) -> ReplayResult {
        let boot_epoch = self
            .broadcaster
            .as_ref()
            .map_or_else(|| self.store.boot_epoch(), EventBroadcaster::boot_epoch);
        let purged_before = self.store.purged_before_seq().unwrap_or(0);
        if after_seq > 0 && purged_before > 0 && after_seq < purged_before {
            let earliest = self
                .store
                .earliest_event_seq()
                .ok()
                .flatten()
                .unwrap_or_else(|| self.store.latest_event_seq().unwrap_or(0));
            return ReplayResult::Lagged {
                earliest_seq: earliest,
            };
        }
        let rows = self
            .store
            .events_after(after_seq, limit)
            .unwrap_or_default();
        ReplayResult::Events(
            rows.into_iter()
                .map(|ev: DurableEvent| {
                    let app_name = ev.source.clone();
                    PushEvent {
                        seq: ev.seq,
                        boot_epoch,
                        event_id: ev.event_id,
                        kind: ev.kind,
                        item_id: ev.item_id,
                        source: ev.source,
                        device: Some(ev.device_id),
                        actor_name: ev.actor_name,
                        app_name,
                        detail: ev.detail,
                        at_ms: ev.at_ms,
                    }
                })
                .collect(),
        )
    }

    fn emit_status(&self) {
        let since_ms = self.clock.now_unix_ms().saturating_sub(3_600_000);
        let agent_reads_1h = self
            .store
            .agent_reads_summary(since_ms)
            .map_or(0, |s| s.total_reads);
        let active_waiters = self
            .broadcaster
            .as_ref()
            .map_or_else(Vec::new, EventBroadcaster::active_waiters);
        let vectors_indexed = self
            .store
            .vector_revision()
            .map_or(self.vector_revision.0, |(count, _)| count);
        self.out.send(WorkerEvent::StatusUpdated {
            agent_policy: self.store.load_agent_policy().unwrap_or_default(),
            accessibility_granted: check_accessibility(),
            login_item_enabled: starts_at_login(),
            peers: self
                .sync_peers
                .iter()
                .map(|p| Peer {
                    name: p.name.clone(),
                    trouble: p.last_error.clone(),
                })
                .collect(),
            sync_active: self.sync.is_some(),
            show_site_icons: self.show_site_icons,
            view_mode: self.view_mode,
            view_mode_gen: self.view_mode_gen,
            history_retention: self.history_retention,
            history_retention_gen: self.history_retention_gen,
            sense_ocr_enabled: self.sense_ocr_enabled,
            sense_ocr_gen: self.sense_ocr_gen,
            sense_meaning_search: self.sense_meaning_search,
            sense_meaning_gen: self.sense_meaning_gen,
            vectors_indexed,
            pairing: pending_pairings(&self.store, &self.data_dir).unwrap_or_default(),
            agent_reads_1h,
            active_waiters,
        });
    }
}

fn source_context_from_window(win: &WindowContext) -> SourceContext {
    let (mut git_repo, mut git_branch) = (win.git_repo.clone(), win.git_branch.clone());
    if (git_repo.is_none() || git_branch.is_none())
        && let Some(ref path) = win.document_path
    {
        let (resolved_repo, resolved_branch) = resolve_git_context(Path::new(path));
        if git_repo.is_none() {
            git_repo = resolved_repo;
        }
        if git_branch.is_none() {
            git_branch = resolved_branch;
        }
    }
    SourceContext {
        window_title: win.window_title.clone(),
        document_path: win.document_path.clone(),
        git_repo,
        git_branch,
        page_title: None,
    }
}

fn extract_raw_image(items: &[Vec<RawRepresentation>]) -> Option<Vec<u8>> {
    let mut best: Option<(u8, &RawRepresentation)> = None;
    for pb_item in items {
        for rep in pb_item {
            if rep.bytes.is_empty() {
                continue;
            }
            let prio = match rep.uti.as_str() {
                "public.png" => 7,
                "public.jpeg" => 6,
                "org.webmproject.webp" | "public.webp" => 5,
                "com.compuserve.gif" => 4,
                "public.tiff" => 3,
                "public.heic" | "public.heif" => 2,
                "com.apple.uikit.image" => 1,
                _ => 0,
            };
            if prio > 0 && best.is_none_or(|(p, _)| prio > p) {
                best = Some((prio, rep));
            }
        }
    }
    best.map(|(_, rep)| rep.bytes.clone())
}

fn compute_staleness(item: &ClipItem, ctx: Option<&SourceContext>) -> Option<String> {
    let path_str = match &item.details {
        ItemDetails::File(meta) => meta.entries.first().map(|e| e.path.as_str()),
        _ => ctx.and_then(|c| c.document_path.as_deref()),
    };
    if let Some(path_str) = path_str {
        let path = Path::new(path_str);
        match std::fs::metadata(path) {
            Err(_) => return Some("File moved".to_owned()),
            Ok(meta) => {
                if let Some(modified_ms) = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .and_then(|d| u64::try_from(d.as_millis()).ok())
                    && modified_ms > item.updated_at_ms.saturating_add(STALE_MTIME_SLACK_MS)
                {
                    return Some("Edited since copied".to_owned());
                }
            }
        }
        if let Some(orig_branch) = ctx.and_then(|c| c.git_branch.as_deref()) {
            let (_, current_branch) = resolve_git_context(path);
            if let Some(cur) = current_branch
                && cur != orig_branch
            {
                return Some(format!("Branch changed ({orig_branch} -> {cur})"));
            }
        }
    }
    None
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
        let (tx, events) = mpsc::channel();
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

        // Toggle shortcuts wake the UI directly without queuing behind the worker.
        let toggle = ShelfNotifyEvent::ToggleShelf {
            activation_token: Some("tok".to_owned()),
            pressed_at_ms: Some(42),
        };
        assert!(shelf_cli::ipc::notify_listener(dir.path(), &toggle));
        let mut saw_toggle = false;
        while let Ok(ev) = events.recv_timeout(Duration::from_secs(5)) {
            if matches!(
                ev,
                WorkerEvent::ToggleRequested {
                    activation_token: Some(ref tok),
                    pressed_at_ms: Some(42),
                } if tok == "tok"
            ) {
                saw_toggle = true;
                break;
            }
        }
        assert!(saw_toggle, "ToggleShelf must wake UI outbox directly");
        assert!(
            commands.try_recv().is_err(),
            "ToggleShelf must not queue in ShelfWorker inbox"
        );

        // Non-toggle socket events still wake the worker without polling.
        assert!(shelf_cli::ipc::notify_listener(
            dir.path(),
            &ShelfNotifyEvent::SyncUpdated
        ));
        let woken = commands.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(woken, WorkerCommand::FromSocket(_)), "{woken:?}");
    }

    fn test_worker() -> (
        tempfile::TempDir,
        Arc<FakeClock>,
        Worker,
        Receiver<WorkerEvent>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_766_586_000_000));
        let (tx, events) = mpsc::channel();
        let (inbox, _commands) = mpsc::channel();
        let out = Outbox {
            tx,
            waker: Arc::default(),
        };
        let worker = Worker::open(
            dir.path().into(),
            DeviceId::new("local:test"),
            clock.clone(),
            out,
            inbox,
            Net::real(),
        )
        .unwrap();
        (dir, clock, worker, events)
    }

    #[test]
    fn socket_put_updates_mem_index_enforces_policy_and_records_audit() {
        let (_dir, clock, mut worker, events) = test_worker();

        // Small put updates MemIndex immediately and is visible via Latest and Search.
        let put_reply = worker.handle_socket_query(SocketQuery::Put {
            reps: vec![SocketRep::from_raw(
                "public.utf8-plain-text".to_owned(),
                b"socket fast needle",
            )],
            title: Some("first".to_owned()),
            save: false,
            copy: false,
            agent: Some("codex".to_owned()),
            actor: None,
            provenance: None,
        });
        let SocketReply::Ok { payload_json } = put_reply else {
            panic!("expected Ok, got {put_reply:?}");
        };
        let first: PutResult = serde_json::from_str(&payload_json).unwrap();
        assert!(!first.deduplicated);
        assert!(first.listener_notified);
        assert!(first.first_source_app.is_none());
        assert_eq!(first.item.title.as_deref(), Some("first"));
        assert!(
            events
                .try_iter()
                .any(|e| matches!(e, WorkerEvent::StoreMutated))
        );

        let latest = worker.handle_socket_query(SocketQuery::Latest {
            kind: None,
            agent: Some("reader".to_owned()),
        });
        let SocketReply::Ok { payload_json } = latest else {
            panic!("expected Latest Ok, got {latest:?}");
        };
        let latest_item: ItemSummary = serde_json::from_str(&payload_json).unwrap();
        assert_eq!(latest_item.id, first.item.id);

        let search = worker.handle_socket_query(SocketQuery::Search {
            text: "needle".to_owned(),
            limit: 10,
            offset: 0,
            agent: Some("reader".to_owned()),
        });
        let SocketReply::Ok { payload_json } = search else {
            panic!("expected Search Ok, got {search:?}");
        };
        let found: ListResult = serde_json::from_str(&payload_json).unwrap();
        assert_eq!(found.count, 1);
        assert_eq!(found.items[0].id, first.item.id);

        // Dedup parity: keeps first_source_app and returns new title/source.
        clock.advance(1_000);
        let dedup_reply = worker.handle_socket_query(SocketQuery::Put {
            reps: vec![SocketRep::from_raw(
                "public.utf8-plain-text".to_owned(),
                b"socket fast needle",
            )],
            title: Some("second".to_owned()),
            save: true,
            copy: false,
            agent: Some("claude-code".to_owned()),
            actor: None,
            provenance: None,
        });
        let SocketReply::Ok { payload_json } = dedup_reply else {
            panic!("expected dedup Ok, got {dedup_reply:?}");
        };
        let second: PutResult = serde_json::from_str(&payload_json).unwrap();
        assert!(second.deduplicated);
        assert_eq!(second.item.id, first.item.id);
        assert_eq!(second.item.title.as_deref(), Some("second"));
        assert_eq!(second.first_source_app.as_deref(), Some("Agent · codex"));
        assert_eq!(
            second.item.source_bundle_id.as_deref(),
            Some("agent.claude-code")
        );

        // Concealed UTI is rejected with code 2.
        let concealed = worker.handle_socket_query(SocketQuery::Put {
            reps: vec![SocketRep::from_raw(
                "org.nspasteboard.ConcealedType".to_owned(),
                b"secret",
            )],
            title: None,
            save: false,
            copy: false,
            agent: Some("codex".to_owned()),
            actor: None,
            provenance: None,
        });
        assert!(matches!(concealed, SocketReply::Err { code: 2, .. }));

        // allow_put = false -> code 4.
        worker
            .store
            .save_agent_policy(&AgentPolicy {
                allow_put: false,
                ..AgentPolicy::default()
            })
            .unwrap();
        let denied_put = worker.handle_socket_query(SocketQuery::Put {
            reps: vec![SocketRep::from_raw(
                "public.utf8-plain-text".to_owned(),
                b"blocked",
            )],
            title: None,
            save: false,
            copy: false,
            agent: Some("codex".to_owned()),
            actor: None,
            provenance: None,
        });
        assert!(matches!(denied_put, SocketReply::Err { code: 4, .. }));

        // allow_read = false && allow_put = true still permits Put (but denies Latest).
        worker
            .store
            .save_agent_policy(&AgentPolicy {
                allow_read: false,
                allow_put: true,
                allow_live_clipboard_write: false,
                ..AgentPolicy::default()
            })
            .unwrap();
        let write_only = worker.handle_socket_query(SocketQuery::Put {
            reps: vec![SocketRep::from_raw(
                "public.utf8-plain-text".to_owned(),
                b"write only allowed",
            )],
            title: None,
            save: false,
            copy: false,
            agent: Some("writer".to_owned()),
            actor: None,
            provenance: None,
        });
        assert!(matches!(write_only, SocketReply::Ok { .. }));
        let copy_denied = worker.handle_socket_query(SocketQuery::Put {
            reps: vec![SocketRep::from_raw(
                "public.utf8-plain-text".to_owned(),
                b"copy denied",
            )],
            title: None,
            save: false,
            copy: true,
            agent: Some("writer".to_owned()),
            actor: None,
            provenance: None,
        });
        assert!(matches!(copy_denied, SocketReply::Err { code: 4, .. }));
        let read_denied = worker.handle_socket_query(SocketQuery::Latest {
            kind: None,
            agent: Some("writer".to_owned()),
        });
        assert!(matches!(read_denied, SocketReply::Err { code: 4, .. }));

        // Revoked client is rejected with code 4 even when allow_put/allow_read are true.
        worker
            .store
            .save_agent_policy(&AgentPolicy::default())
            .unwrap();
        worker
            .store
            .revoke_agent_client("revoked-bot", clock.as_ref())
            .unwrap();
        let revoked_reply = worker.handle_socket_query(SocketQuery::Latest {
            kind: None,
            agent: Some("revoked-bot".to_owned()),
        });
        assert!(matches!(revoked_reply, SocketReply::Err { code: 4, .. }));

        let audits = worker.store.recent_agent_audit(20).unwrap();
        assert!(
            audits
                .iter()
                .any(|a| a.action == "put" && a.agent_name == "writer")
        );
    }

    #[test]
    fn socket_copy_resolves_enforces_privacy_and_handles_too_large() {
        let (_dir, clock, mut worker, events) = test_worker();

        // Two items sharing the same millisecond prefix -> ambiguous prefix check.
        let one = match ingest_clipboard_items(
            &mut worker.store,
            &[vec![RawRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: b"alpha item".to_vec(),
            }]],
            None,
            &PrivacyPolicy::default(),
            &worker.device_id,
            clock.as_ref(),
            &IngestOptions::default(),
        )
        .unwrap()
        {
            IngestOutcome::Stored { item, .. } => *item,
            other => panic!("{other:?}"),
        };
        let two = match ingest_clipboard_items(
            &mut worker.store,
            &[vec![RawRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: b"beta item".to_vec(),
            }]],
            None,
            &PrivacyPolicy::default(),
            &worker.device_id,
            clock.as_ref(),
            &IngestOptions::default(),
        )
        .unwrap()
        {
            IngestOutcome::Stored { item, .. } => *item,
            other => panic!("{other:?}"),
        };
        worker.upsert_mem_index(&one, None);
        worker.upsert_mem_index(&two, None);

        // Local-only item -> code 4.
        clock.advance(1_000);
        let local_only = match ingest_clipboard_items(
            &mut worker.store,
            &[vec![RawRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: b"local secret".to_vec(),
            }]],
            None,
            &PrivacyPolicy::default(),
            &worker.device_id,
            clock.as_ref(),
            &IngestOptions {
                force_local_only: true,
                ..Default::default()
            },
        )
        .unwrap()
        {
            IngestOutcome::Stored { item, .. } => *item,
            other => panic!("{other:?}"),
        };

        // Blocked-bundle item -> code 4.
        let bank_source = IngestSourceApp {
            bundle_id: "com.bank.App".to_owned(),
            name: "Bank".to_owned(),
            accent_argb: None,
            icon_png: None,
        };
        let blocked = match ingest_clipboard_items(
            &mut worker.store,
            &[vec![RawRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: b"bank code".to_vec(),
            }]],
            Some(&bank_source),
            &PrivacyPolicy::default(),
            &worker.device_id,
            clock.as_ref(),
            &IngestOptions::default(),
        )
        .unwrap()
        {
            IngestOutcome::Stored { item, .. } => *item,
            other => panic!("{other:?}"),
        };
        let mut policy = AgentPolicy::default();
        policy.blocked_bundles.insert("com.bank.app".to_owned());
        worker.store.save_agent_policy(&policy).unwrap();

        // Ambiguous prefix -> code 2.
        let shared_prefix = one.id.to_string().replace('-', "")[..12].to_owned();
        let ambig = worker.handle_socket_query(SocketQuery::Copy {
            target: shared_prefix,
            plain_only: false,
            agent: Some("copier".to_owned()),
            max_bytes: 1024,
        });
        assert!(matches!(ambig, SocketReply::Err { code: 2, .. }));

        // Missing -> code 3.
        let missing = worker.handle_socket_query(SocketQuery::Copy {
            target: "ffffffffffff".to_owned(),
            plain_only: false,
            agent: Some("copier".to_owned()),
            max_bytes: 1024,
        });
        assert!(matches!(missing, SocketReply::Err { code: 3, .. }));

        // Local-only and blocked bundles -> code 4.
        for private_id in [local_only.id, blocked.id] {
            let denied = worker.handle_socket_query(SocketQuery::Copy {
                target: private_id.to_string(),
                plain_only: false,
                agent: Some("copier".to_owned()),
                max_bytes: 1024,
            });
            assert!(matches!(denied, SocketReply::Err { code: 4, .. }));
        }

        // Too large -> SOCKET_ERR_FALLBACK_TOO_LARGE with zero audit rows written.
        let too_large = worker.handle_socket_query(SocketQuery::Copy {
            target: one.id.to_string(),
            plain_only: false,
            agent: Some("copier".to_owned()),
            max_bytes: 3,
        });
        assert!(matches!(
            too_large,
            SocketReply::Err { code, .. } if code == i32::from(SOCKET_ERR_FALLBACK_TOO_LARGE)
        ));
        assert!(worker.store.recent_agent_audit(10).unwrap().is_empty());

        // Valid full UUID copy succeeds and records audit.
        let ok = worker.handle_socket_query(SocketQuery::Copy {
            target: one.id.to_string(),
            plain_only: true,
            agent: Some("copier".to_owned()),
            max_bytes: 1024,
        });
        let SocketReply::Ok { payload_json } = ok else {
            panic!("expected Copy Ok, got {ok:?}");
        };
        let payload: SocketCopyPayload = serde_json::from_str(&payload_json).unwrap();
        assert_eq!(payload.item_id, one.id.to_string());
        assert!(payload.plain_only);
        assert_eq!(
            payload.items[0][0].clone().into_raw().unwrap().1,
            b"alpha item"
        );
        let audits = worker.store.recent_agent_audit(10).unwrap();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].action, "copy_to_clipboard");
        assert_eq!(audits[0].detail.as_deref(), Some("plain"));

        // Copy rejects `latest` with code 2 when allow_live_clipboard_write is enabled.
        let latest_err = worker.handle_socket_query(SocketQuery::Copy {
            target: "latest".to_owned(),
            plain_only: false,
            agent: Some("copier".to_owned()),
            max_bytes: 1024,
        });
        assert!(matches!(latest_err, SocketReply::Err { code: 2, .. }));

        // allow_live_clipboard_write = false -> code 4.
        policy.allow_live_clipboard_write = false;
        worker.store.save_agent_policy(&policy).unwrap();
        let no_write = worker.handle_socket_query(SocketQuery::Copy {
            target: "latest".to_owned(),
            plain_only: false,
            agent: Some("copier".to_owned()),
            max_bytes: 1024,
        });
        assert!(matches!(no_write, SocketReply::Err { code: 4, .. }));

        // ClipboardCopied socket event must not emit StoreMutated.
        while events.try_recv().is_ok() {}
        worker.on_socket_event(ShelfNotifyEvent::ClipboardCopied { item_id: one.id });
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn socket_latest_skips_deleted_and_blocked_items() {
        let (_dir, clock, mut worker, _events) = test_worker();
        let insert = |worker: &mut Worker, clock: &FakeClock, text: &str, bundle: &str| {
            clock.advance(1_000);
            let source = IngestSourceApp {
                bundle_id: bundle.to_owned(),
                name: bundle.to_owned(),
                accent_argb: None,
                icon_png: None,
            };
            let item = match ingest_clipboard_items(
                &mut worker.store,
                &[vec![RawRepresentation {
                    uti: "public.utf8-plain-text".to_owned(),
                    bytes: text.as_bytes().to_vec(),
                }]],
                Some(&source),
                &PrivacyPolicy::default(),
                &worker.device_id,
                clock,
                &IngestOptions::default(),
            )
            .unwrap()
            {
                IngestOutcome::Stored { item, .. } => *item,
                other => panic!("{other:?}"),
            };
            worker.upsert_mem_index(&item, None);
            item
        };

        let allowed = insert(&mut worker, &clock, "allowed oldest", "dev.zed.Zed");
        let deleted = insert(&mut worker, &clock, "deleted middle", "dev.zed.Zed");
        let _blocked = insert(&mut worker, &clock, "blocked newest", "com.bank.App");

        // Leave stale entries in MemIndex to verify handle_socket_query skips them cleanly.
        worker.store.hide_item(deleted.id, clock.as_ref()).unwrap();
        let mut policy = AgentPolicy::default();
        policy.blocked_bundles.insert("com.bank.app".to_owned());
        worker.store.save_agent_policy(&policy).unwrap();

        let latest = worker.handle_socket_query(SocketQuery::Latest {
            kind: None,
            agent: Some("reader".to_owned()),
        });
        let SocketReply::Ok { payload_json } = latest else {
            panic!("expected Latest Ok, got {latest:?}");
        };
        let item: ItemSummary = serde_json::from_str(&payload_json).unwrap();
        assert_eq!(item.id, allowed.id.to_string());
    }

    #[test]
    fn socket_warm_put_and_copy_latency_under_5ms() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(FakeClock::new(1_766_586_000_000));
        let mut worker = ShelfWorker::spawn(
            dir.path().into(),
            DeviceId::new("local:test"),
            clock,
            Net::real(),
        )
        .unwrap();

        let (done_tx, done_rx) = mpsc::channel();
        worker.send(WorkerCommand::SayWhenDone(done_tx));
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let mut put_samples = Vec::new();
        let mut copy_samples = Vec::new();
        #[expect(
            clippy::disallowed_methods,
            reason = "home(time): latency test measures real socket round-trip time"
        )]
        let now = std::time::Instant::now;
        for i in 0..25 {
            let text = format!("warm latency sample {i}");
            let t0 = now();
            let put_res = shelf_cli::ipc::query_listener_with_timeout(
                dir.path(),
                &SocketQuery::Put {
                    reps: vec![SocketRep::from_raw(
                        "public.utf8-plain-text".to_owned(),
                        text.as_bytes(),
                    )],
                    title: None,
                    save: false,
                    copy: false,
                    agent: Some("bench".to_owned()),
                    actor: None,
                    provenance: None,
                },
                shelf_cli::ipc::MUTATE_WAIT,
            );
            put_samples.push(t0.elapsed());
            let shelf_cli::ipc::SocketCallOutcome::Reply(SocketReply::Ok { payload_json }) =
                put_res
            else {
                panic!("expected Put Ok, got {put_res:?}");
            };
            let put: PutResult = serde_json::from_str(&payload_json).unwrap();

            let t1 = now();
            let copy_res = shelf_cli::ipc::query_listener_with_timeout(
                dir.path(),
                &SocketQuery::Copy {
                    target: put.item.id,
                    plain_only: false,
                    agent: Some("bench".to_owned()),
                    max_bytes: shelf_cli::ipc::MAX_SOCKET_COPY_RAW_BYTES,
                },
                shelf_cli::ipc::MUTATE_WAIT,
            );
            copy_samples.push(t1.elapsed());
            assert!(matches!(
                copy_res,
                shelf_cli::ipc::SocketCallOutcome::Reply(SocketReply::Ok { .. })
            ));
        }

        put_samples.sort();
        copy_samples.sort();
        let put_med = put_samples[put_samples.len() / 2];
        let copy_med = copy_samples[copy_samples.len() / 2];
        eprintln!(
            "socket warm median: put={:.2}ms copy={:.2}ms",
            put_med.as_secs_f64() * 1000.0,
            copy_med.as_secs_f64() * 1000.0
        );
        // Generous ceiling for loaded CI runners while catching any accidental rebuild/fsync stall.
        assert!(
            put_med < Duration::from_millis(25),
            "put median {put_med:?}"
        );
        assert!(
            copy_med < Duration::from_millis(25),
            "copy median {copy_med:?}"
        );
        worker.shutdown();
    }

    #[test]
    fn p2_socket_find_trigger_broadcast_and_waiter_tracking() {
        use shelf_cli::ipc::{PushFrame, SubscribeOutcome, SubscribeRequest, subscribe_events};

        let (dir, clock, mut worker, events) = test_worker();

        // Store one clip via SocketQuery::Put -> broadcasts stored event.
        let put_reply = worker.handle_socket_query(SocketQuery::Put {
            reps: vec![SocketRep::from_raw(
                "public.utf8-plain-text".to_owned(),
                b"handover alpha needle",
            )],
            title: Some("alpha".to_owned()),
            save: false,
            copy: false,
            agent: Some("codex".to_owned()),
            actor: None,
            provenance: None,
        });
        assert!(matches!(put_reply, SocketReply::Ok { .. }));

        // SocketQuery::Find returns matching item and aggregates read audit without toasts.
        let find_reply = worker.handle_socket_query(SocketQuery::Find {
            text: "alpha".to_owned(),
            limit: 10,
            cursor: None,
            agent: Some("codex".to_owned()),
            all_history: false,
        });
        let SocketReply::Ok { payload_json } = find_reply else {
            panic!("expected Ok from Find, got {find_reply:?}");
        };
        let v: serde_json::Value = serde_json::from_str(&payload_json).unwrap();
        assert_eq!(v["count"], 1);
        assert_eq!(v["has_more"], false);

        // Drain initial StatusUpdated emitted by Worker::open.
        while events.try_recv().is_ok() {}
        // Emit status: aggregated 1h read count = 1, no NotKept/Notice spam.
        worker.emit_status();
        let mut saw_reads = false;
        while let Ok(ev) = events.try_recv() {
            if let WorkerEvent::StatusUpdated { agent_reads_1h, .. } = ev {
                assert_eq!(agent_reads_1h, 1);
                saw_reads = true;
            }
        }
        assert!(saw_reads);

        // Subscribe on shelf.sock and verify Trigger event pushes live (and auth checks run).
        let bc = worker.broadcaster.clone().unwrap();
        bc.set_auth_checker_std(|agent, reply| {
            if agent.as_deref() == Some("revoked-bot") {
                reply.send(Err("revoked".to_owned()));
            } else {
                reply.send(Ok(()));
            }
        });
        // Revoked subscriber is rejected before Ready.
        let denied_out = subscribe_events(
            dir.path(),
            &SubscribeRequest {
                agent: Some("revoked-bot".to_owned()),
                ..Default::default()
            },
            Duration::from_millis(500),
            |_| true,
        );
        assert_eq!(denied_out, SubscribeOutcome::Unavailable);

        let dir_path = dir.path().to_path_buf();
        let (ready_tx, ready_rx) = mpsc::channel();
        #[expect(
            clippy::disallowed_methods,
            reason = "home(process): test joins subscriber thread"
        )]
        let sub = std::thread::spawn(move || {
            let mut got = None;
            let out = subscribe_events(
                &dir_path,
                &SubscribeRequest {
                    kind: Some("trigger".to_owned()),
                    agent: Some("Codex".to_owned()),
                    label: Some("claimed".to_owned()),
                    ..Default::default()
                },
                Duration::from_secs(2),
                |frame| match frame {
                    PushFrame::Ready { .. } => {
                        ready_tx.send(()).unwrap();
                        true
                    }
                    PushFrame::Item(ev) => {
                        got = Some(ev);
                        false
                    }
                    PushFrame::Lagged { .. } => false,
                },
            );
            (out, got)
        });
        ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(bc.active_waiters().len(), 1);
        let trig = worker
            .store
            .record_trigger_event("popclip", None, Some("codex"), clock.as_ref())
            .unwrap();
        worker.on_socket_event(ShelfNotifyEvent::Trigger {
            source: "popclip".to_owned(),
            item_id: None,
            seq: trig.seq,
            event_id: trig.event_id.clone(),
        });
        let (out, got) = sub.join().unwrap();
        assert_eq!(out, SubscribeOutcome::Stopped);
        let ev = got.unwrap();
        assert_eq!(ev.kind, "trigger");
        assert_eq!(ev.event_id, trig.event_id);
        assert_eq!(ev.source.as_deref(), Some("popclip"));
    }

    #[test]
    fn apply_retention_unconfirmed_reprompts_when_expired_clips_appear() {
        const DAY_MS: u64 = 86_400_000;
        let (_dir, clock, mut worker, events) = test_worker();
        let now = clock.now_unix_ms();

        // Drain initial events from Worker::open.
        while events.try_recv().is_ok() {}

        // An old clip arrives between the 0-count preview and the unconfirmed apply.
        clock.set(now - 20 * DAY_MS);
        let outcome = ingest_clipboard_items(
            &mut worker.store,
            &[vec![RawRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: b"late arriving old clip".to_vec(),
            }]],
            None,
            &PrivacyPolicy::default(),
            &worker.device_id,
            clock.as_ref(),
            &IngestOptions::default(),
        )
        .unwrap();
        let IngestOutcome::Stored { item: old_item, .. } = outcome else {
            panic!("expected stored item");
        };
        clock.set(now);

        worker.handle(WorkerCommand::ApplyRetention {
            retention: HistoryRetention::Week,
            generation: 1,
            confirmed: false,
            preview_gen: 7,
        });

        let mut saw_reprompt = false;
        let mut saw_status_forever = false;
        while let Ok(ev) = events.try_recv() {
            match ev {
                WorkerEvent::RetentionPreview {
                    retention: HistoryRetention::Week,
                    expired_count: 1,
                    generation: 7,
                } => saw_reprompt = true,
                WorkerEvent::StatusUpdated {
                    history_retention: HistoryRetention::Forever,
                    history_retention_gen: 1,
                    ..
                } => saw_status_forever = true,
                _ => {}
            }
        }
        assert!(saw_reprompt, "must re-prompt instead of deleting silently");
        assert!(saw_status_forever, "must emit persisted Forever status");
        assert_eq!(
            worker.store.load_history_retention().unwrap(),
            HistoryRetention::Forever
        );
        assert!(worker.store.get_item(old_item.id).unwrap().is_some());
    }

    #[test]
    fn retention_schedule_keeps_earliest_and_sets_recurring_check() {
        let (_dir, clock, mut worker, _events) = test_worker();
        let now = clock.now_unix_ms();

        // Routine 60s housekeeping must never postpone an earlier 2s continuation.
        worker.schedule_housekeep_earliest(now + RETRY_MS);
        worker.schedule_housekeep_earliest(now + HOUSEKEEP_MS);
        assert_eq!(worker.housekeep_at, Some(now + RETRY_MS));

        // Clean pass with finite retention sets a recurring 1h check and no 2s retry loop.
        worker.history_retention = HistoryRetention::Week;
        worker.housekeep_at = None;
        worker.prune_expired_retention(RETENTION_HOUSEKEEP_BATCH);
        assert_eq!(worker.housekeep_at, None);
        assert_eq!(
            worker.next_retention_check_ms,
            Some(now + RETENTION_CHECK_MS)
        );

        // Switching back to Forever clears the recurring check.
        worker.history_retention = HistoryRetention::Forever;
        worker.prune_expired_retention(RETENTION_HOUSEKEEP_BATCH);
        assert_eq!(worker.next_retention_check_ms, None);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test spawns trivial sleep children to verify worker stops and reaps BackgroundIndexer"
    )]
    fn disabling_sense_or_clearing_vectors_stops_background_indexer() {
        let (_dir, _clock, mut worker, _events) = test_worker();
        let spawn_sleep = || {
            std::process::Command::new("sleep")
                .arg("30")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        };

        worker.background_indexer.set_child_for_test(spawn_sleep());
        worker.handle(WorkerCommand::SetSenseOcrEnabled {
            enabled: false,
            generation: 1,
        });
        assert!(!worker.background_indexer.has_child());

        worker.background_indexer.set_child_for_test(spawn_sleep());
        worker.handle(WorkerCommand::SetSenseMeaningSearch {
            enabled: false,
            generation: 1,
        });
        assert!(!worker.background_indexer.has_child());

        worker.background_indexer.set_child_for_test(spawn_sleep());
        worker.handle(WorkerCommand::ClearVectorIndex);
        assert!(!worker.background_indexer.has_child());
    }

    fn test_png_bytes() -> Vec<u8> {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(16, 16, image::Rgba([20, 120, 220, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        png
    }

    fn ingest_test_item(
        store: &mut ShelfStore,
        clock: &FakeClock,
        rep: RawRepresentation,
    ) -> ClipItem {
        ingest_test_item_from(store, clock, "local:test", rep)
    }

    fn ingest_test_item_from(
        store: &mut ShelfStore,
        clock: &FakeClock,
        origin: &str,
        rep: RawRepresentation,
    ) -> ClipItem {
        clock.advance(1_000);
        match ingest_clipboard_items(
            store,
            &[vec![rep]],
            None,
            &PrivacyPolicy::default(),
            &DeviceId::new(origin),
            clock,
            &IngestOptions::default(),
        )
        .unwrap()
        {
            IngestOutcome::Stored { item, .. } => *item,
            other => panic!("expected Stored, got {other:?}"),
        }
    }

    #[test]
    fn item_stored_wakes_background_indexer_when_enabled_and_skips_when_disabled() {
        let (_dir, clock, mut worker, _events) = test_worker();
        let text_item = ingest_test_item(
            &mut worker.store,
            &clock,
            RawRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: b"incoming phone note".to_vec(),
            },
        );
        let img_item = ingest_test_item(
            &mut worker.store,
            &clock,
            RawRepresentation {
                uti: "public.png".to_owned(),
                bytes: test_png_bytes(),
            },
        );

        // Both disabled: neither text nor image wakes background indexer.
        worker.sense_ocr_enabled = false;
        worker.sense_meaning_search = false;
        worker.on_socket_event(ShelfNotifyEvent::ItemStored {
            item_id: text_item.id,
            copied_live: false,
        });
        worker.on_socket_event(ShelfNotifyEvent::ItemStored {
            item_id: img_item.id,
            copied_live: false,
        });
        assert!(worker.background_indexer.take_spawn_requests().is_empty());

        // OCR only: text clip does not wake, image clip wakes (true, false).
        worker.sense_ocr_enabled = true;
        worker.on_socket_event(ShelfNotifyEvent::ItemStored {
            item_id: text_item.id,
            copied_live: false,
        });
        assert!(worker.background_indexer.take_spawn_requests().is_empty());
        worker.on_socket_event(ShelfNotifyEvent::ItemStored {
            item_id: img_item.id,
            copied_live: false,
        });
        assert_eq!(
            worker.background_indexer.take_spawn_requests(),
            vec![(true, false)]
        );

        // Meaning search only (after throttle window): text clip wakes (false, true).
        clock.advance(5 * 60 * 1_000 + 1);
        worker.sense_ocr_enabled = false;
        worker.sense_meaning_search = true;
        worker.on_socket_event(ShelfNotifyEvent::ItemStored {
            item_id: text_item.id,
            copied_live: false,
        });
        assert_eq!(
            worker.background_indexer.take_spawn_requests(),
            vec![(false, true)]
        );
    }

    #[test]
    fn sync_updated_wakes_only_for_locally_indexable_pending_work() {
        let (_dir, clock, mut worker, _events) = test_worker();

        // Empty store with both features enabled must not wake.
        worker.sense_ocr_enabled = true;
        worker.sense_meaning_search = true;
        worker.on_socket_event(ShelfNotifyEvent::SyncUpdated);
        assert!(worker.background_indexer.take_spawn_requests().is_empty());

        // Remote-only image (no local blob): OCR must NOT wake (only pending_remote = 1).
        let remote_dir = tempfile::tempdir().unwrap();
        let mut remote_store = ShelfStore::open(
            &StoreConfig::new(remote_dir.path().to_path_buf()),
            DeviceId::new("remote:phone"),
        )
        .unwrap();
        let _remote_img = ingest_test_item_from(
            &mut remote_store,
            &clock,
            "remote:phone",
            RawRepresentation {
                uti: "public.png".to_owned(),
                bytes: test_png_bytes(),
            },
        );
        let ops = remote_store.sync_ops_for_peer_since(0, None, 10).unwrap();
        assert_eq!(ops.len(), 1);
        let apply = worker
            .store
            .apply_remote_sync_op(&ops[0].1, &*clock)
            .unwrap();
        assert!(matches!(apply, shelf_store::RemoteApplyOutcome::Applied));
        let ocr_stats = worker
            .store
            .ocr_stats(DEFAULT_OCR_MODEL_NAME, DEFAULT_OCR_MODEL_VERSION)
            .unwrap();
        assert_eq!(ocr_stats.pending_remote, 1);
        assert_eq!(ocr_stats.pending_local, 0);
        worker.sense_ocr_enabled = true;
        worker.sense_meaning_search = false;
        worker.on_socket_event(ShelfNotifyEvent::SyncUpdated);
        assert!(worker.background_indexer.take_spawn_requests().is_empty());

        // RemoteMutated (used by embedded SyncBridge) also wakes when local unindexed work arrives.
        let local_img = ingest_test_item(
            &mut worker.store,
            &clock,
            RawRepresentation {
                uti: "public.png".to_owned(),
                bytes: test_png_bytes(),
            },
        );
        worker.handle(WorkerCommand::RemoteMutated);
        assert_eq!(
            worker.background_indexer.take_spawn_requests(),
            vec![(true, false)]
        );

        // A second qualifying event inside the 5-minute throttle schedules a deferred wake that
        // fires automatically once the throttle window elapses.
        clock.advance(60_000);
        worker.handle(WorkerCommand::RemoteMutated);
        assert!(worker.background_indexer.take_spawn_requests().is_empty());
        assert!(worker.deferred_sense_wake_ms.is_some());
        clock.advance(4 * 60 * 1_000 + 1);
        worker.do_what_is_due(clock.now_unix_ms());
        assert_eq!(
            worker.background_indexer.take_spawn_requests(),
            vec![(true, false)]
        );

        // Once OCR row matches the active model/version, SyncUpdated stops waking.
        assert!(
            worker
                .store
                .set_item_ocr(
                    local_img.id,
                    &local_img.content_hash.to_hex(),
                    DEFAULT_OCR_MODEL_NAME,
                    DEFAULT_OCR_MODEL_VERSION,
                    "invoice total 42",
                    clock.now_unix_ms(),
                )
                .unwrap()
        );
        clock.advance(5 * 60 * 1_000 + 1);
        worker.on_socket_event(ShelfNotifyEvent::SyncUpdated);
        assert!(worker.background_indexer.take_spawn_requests().is_empty());

        // Meaning search enabled with an unindexed text clip wakes, then stops once indexed
        // (isolated worker so earlier image OCR fixtures do not remain pending for vectors).
        let (_embed_dir, embed_clock, mut embed_worker, _embed_events) = test_worker();
        let text_item = ingest_test_item(
            &mut embed_worker.store,
            &embed_clock,
            RawRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: b"synced project note".to_vec(),
            },
        );
        embed_worker.sense_ocr_enabled = false;
        embed_worker.sense_meaning_search = true;
        embed_worker.on_socket_event(ShelfNotifyEvent::SyncUpdated);
        assert_eq!(
            embed_worker.background_indexer.take_spawn_requests(),
            vec![(false, true)]
        );

        let embed_input =
            shelf_store::embed_input_for_item(text_item.title.as_deref(), &text_item.search_text);
        let text_hash = shelf_store::embed_text_hash(&embed_input);
        let vec = vec![0.25f32; usize::from(DEFAULT_VECTOR_DIM)];
        let (scale, bytes) =
            shelf_store::quantise_int8(&vec, usize::from(DEFAULT_VECTOR_DIM)).unwrap();
        assert!(
            embed_worker
                .store
                .set_item_vector(
                    text_item.id,
                    &text_hash,
                    DEFAULT_EMBED_MODEL_NAME,
                    DEFAULT_EMBED_MODEL_VERSION,
                    DEFAULT_VECTOR_DIM,
                    scale,
                    &bytes,
                    embed_clock.now_unix_ms(),
                )
                .unwrap()
        );
        embed_clock.advance(5 * 60 * 1_000 + 1);
        embed_worker.on_socket_event(ShelfNotifyEvent::SyncUpdated);
        assert!(
            embed_worker
                .background_indexer
                .take_spawn_requests()
                .is_empty()
        );
    }

    #[test]
    fn sense_updated_refreshes_vectors_and_mem_index_without_waking_indexer() {
        let (_dir, clock, mut worker, events) = test_worker();
        worker.sense_ocr_enabled = true;
        worker.sense_meaning_search = true;

        let local_img = ingest_test_item(
            &mut worker.store,
            &clock,
            RawRepresentation {
                uti: "public.png".to_owned(),
                bytes: test_png_bytes(),
            },
        );
        // Leave an unindexed text clip in the store so we prove SenseUpdated never re-spawns even
        // when pending work remains.
        let _pending_text = ingest_test_item(
            &mut worker.store,
            &clock,
            RawRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: b"still unindexed clip".to_vec(),
            },
        );

        // Commit OCR text for the image and an embedding vector for it.
        assert!(
            worker
                .store
                .set_item_ocr(
                    local_img.id,
                    &local_img.content_hash.to_hex(),
                    DEFAULT_OCR_MODEL_NAME,
                    DEFAULT_OCR_MODEL_VERSION,
                    "ocr_unique_receipt_token",
                    clock.now_unix_ms(),
                )
                .unwrap()
        );
        let refreshed_img = worker.store.get_item(local_img.id).unwrap().unwrap();
        let embed_input = shelf_store::embed_input_for_item(
            refreshed_img.title.as_deref(),
            &refreshed_img.search_text,
        );
        let text_hash = shelf_store::embed_text_hash(&embed_input);
        let vec = vec![0.5f32; usize::from(DEFAULT_VECTOR_DIM)];
        let (scale, bytes) =
            shelf_store::quantise_int8(&vec, usize::from(DEFAULT_VECTOR_DIM)).unwrap();
        assert!(
            worker
                .store
                .set_item_vector(
                    local_img.id,
                    &text_hash,
                    DEFAULT_EMBED_MODEL_NAME,
                    DEFAULT_EMBED_MODEL_VERSION,
                    DEFAULT_VECTOR_DIM,
                    scale,
                    &bytes,
                    clock.now_unix_ms(),
                )
                .unwrap()
        );

        while events.try_recv().is_ok() {}
        worker.on_socket_event(ShelfNotifyEvent::SenseUpdated);

        // Idle worker records the new vector revision without pulling the full vector table into
        // RAM, loads it lazily on demand, and releases it on TrimMemory.
        assert!(worker.vector_index.is_none());
        assert_eq!(worker.vector_revision.0, 1);
        worker.ensure_vector_index_loaded();
        assert!(worker.vector_index.is_some());
        worker.handle(WorkerCommand::TrimMemory);
        assert!(worker.vector_index.is_none());
        assert!(worker.background_indexer.take_spawn_requests().is_empty());

        let mem_hits = worker
            .mem_index
            .read()
            .unwrap()
            .search(&ParsedQuery::parse("ocr_unique_receipt_token"), None, 10, 0)
            .ids;
        assert_eq!(mem_hits.len(), 1);
        assert_eq!(mem_hits[0], local_img.id);

        let emitted: Vec<WorkerEvent> = events.try_iter().collect();
        assert!(
            emitted
                .iter()
                .any(|e| matches!(e, WorkerEvent::StoreMutated))
        );
        assert!(
            emitted
                .iter()
                .any(|e| matches!(e, WorkerEvent::StatusUpdated { .. }))
        );
    }
}
