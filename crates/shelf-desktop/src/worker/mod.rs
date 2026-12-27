//! Dedicated background worker thread for `shelf-desktop`.
//!
//! Owns `ShelfStore`, `IpcListener` (`shelf.sock`), and Zstd/WebP disk I/O so the UI thread never
//! blocks on SQLite queries, compression, syntax highlighting or thumbnail reads. Never calls
//! AppKit. Strictly joins on `Drop`.

mod capture;
mod sense_bridge;
mod socket_ipc;
mod sync_bridge;
#[cfg(test)]
mod tests;

use std::collections::{HashSet, VecDeque};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

use rune::Waker;
use rune_highlights::Highlighter;
use shelf_cli::content::plain_text_of;
use shelf_cli::files::sweep_exports;
use shelf_cli::ipc::{
    ActiveWaiter, EventBroadcaster, IpcListener, IpcThread, ShelfNotifyEvent, SocketQuery,
    SocketReply,
};
use shelf_core::{AgentPolicy, Clock, LocalTime, Page, ParsedQuery};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use shelf_platform::PasteInjectorBackend;
use shelf_platform::{ClipboardRepresentation, ClipboardSnapshot, WindowContext};
use shelf_protocol::{
    ActorAttestation, ActorKind, ActorMeta, ClipEvent, ClipEventKind, ClipItem, ClipProvenance,
    ClipTrailSummary, ContentHash, ContentKind, DeviceId, FetchState, ItemId, ItemPresence,
    SourceContext,
};
use shelf_store::{
    DEFAULT_MEANING_MIN_SCORE, HistoryRetention, IngestSourceApp, MemIndex, RawRepresentation,
    SearchCursor, ShelfStore, SiteIcon, StoreConfig, StoreError, SyncPeerRecord, VectorIndex, Wait,
    WallTime, dots_of,
};
use shelf_sync::{InboxTokenSummary, PairingRequest, pending_pairings};

use crate::away::Away;
use crate::filters::FilterState;
use crate::model::{CardItem, CodeSpans, Row, card_width};
use crate::sense_client::{BackgroundIndexer, EmbedQueryReply, SenseClient, SenseQueryJob};
use crate::site_icons::{Answer, Ask, Net, SiteIcons};
use crate::state::ViewMode;
use crate::sync_bridge::SyncBridge;
use crate::theme::Faint;
use crate::time::{offset_secs_from_wall, wall_time_with_offset};

pub(crate) use capture::copied;
use capture::{counts, is_overtaken};
pub(crate) use sync_bridge::{
    ActivePhonePairing, PhoneHostTarget, PhoneHostView, next_default_phone_name,
};

/// How often the database is checked for outside changes when `shelf watch` owns the socket.
const WATCH_STORE_MS: u64 = 1_000;
/// Quiet time before old files are swept and SQLite is asked to give memory back.
pub(super) const HOUSEKEEP_MS: u64 = 60_000;
/// Retention period for local `search_miss` rows pruned at startup (90 days).
const SEARCH_MISS_RETENTION_MS: u64 = 90 * 86_400_000;
/// Grace after the undo window, so a last-moment ⌘Z always wins.
pub(super) const ERASE_GRACE_MS: u64 = 1_000;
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
/// Bounded retention pruning batch when the user applies a shorter retention window.
const RETENTION_APPLY_BATCH: usize = 500;
/// Bounded retention pruning batch on startup and periodic housekeeping ticks.
const RETENTION_HOUSEKEEP_BATCH: usize = 200;
/// How soon to try again when another program was using the history.
pub(super) const RETRY_MS: u64 = 2_000;
/// Tries to write what still waits when Shelf quits. SQLite waits a few seconds at each.
const TRIES_AT_QUIT: usize = 4;
/// Clips read from the store at a time when more than a page is wanted. Bounds memory.
const READ_CHUNK: usize = 500;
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
    /// Probe the local inbox and paired peers for phone-pairing readiness and active tokens.
    RefreshPhonePairing { refresh_gen: u64 },
    /// Mint a revocable bearer token for pairing a phone against `target`.
    MintPhoneToken {
        action_gen: u64,
        target: PhoneHostTarget,
        name: String,
    },
    /// Revoke an active phone token on `target`.
    RevokePhoneToken {
        action_gen: u64,
        target: PhoneHostTarget,
        token_id: String,
    },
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
    /// Authoritative set of phone-hosting candidates before incremental probe updates stream in.
    PhoneHostsReset {
        refresh_gen: u64,
        targets: Vec<PhoneHostTarget>,
    },
    /// Probe result for one phone-hosting candidate (`Local` or paired `Peer`).
    PhoneHostUpdated {
        refresh_gen: u64,
        view: PhoneHostView,
    },
    /// One-time phone pairing token created on `target` (`setup_url` redacted in `Debug`).
    PhoneTokenCreated {
        action_gen: u64,
        target: PhoneHostTarget,
        host_name: String,
        token: InboxTokenSummary,
        setup_url: String,
    },
    /// Active phone token revoked on `target`.
    PhoneTokenRevoked {
        action_gen: u64,
        target: PhoneHostTarget,
        token_id: String,
    },
    /// Error from minting or revoking a phone pairing token.
    PhoneActionError {
        action_gen: u64,
        message: String,
    },
    /// Fatal worker initialisation error surfaced clearly in the UI.
    FatalError(String),
}

impl std::fmt::Debug for WorkerEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IndexReady(_) => f.write_str("IndexReady(..)"),
            Self::UtcOffset(offset) => f.debug_tuple("UtcOffset").field(offset).finish(),
            Self::Results {
                generation,
                reading,
                rows,
                next,
                total,
            } => f
                .debug_struct("Results")
                .field("generation", generation)
                .field("reading", reading)
                .field("rows_len", &rows.len())
                .field("next", next)
                .field("total", total)
                .finish(),
            Self::Cards { cards, gone } => f
                .debug_struct("Cards")
                .field("cards_len", &cards.len())
                .field("gone", gone)
                .finish(),
            Self::PrefetchedContent { id, items } => f
                .debug_struct("PrefetchedContent")
                .field("id", id)
                .field("items_len", &items.len())
                .finish(),
            Self::PreviewContextLoaded {
                id,
                trail,
                staleness,
            } => f
                .debug_struct("PreviewContextLoaded")
                .field("id", id)
                .field("trail", trail)
                .field("staleness", staleness)
                .finish(),
            Self::Pictures { thumbs, icons } => f
                .debug_struct("Pictures")
                .field("thumbs_len", &thumbs.len())
                .field("icons_len", &icons.len())
                .finish(),
            Self::SiteIcon { site, icon } => f
                .debug_struct("SiteIcon")
                .field("site", site)
                .field("icon", icon)
                .finish(),
            Self::Page { address } => f.debug_struct("Page").field("address", address).finish(),
            Self::StoreMutated => f.write_str("StoreMutated"),
            Self::ClipCaptured { id, created_at_ms } => f
                .debug_struct("ClipCaptured")
                .field("id", id)
                .field("created_at_ms", created_at_ms)
                .finish(),
            Self::MeaningResults { generation, cards } => f
                .debug_struct("MeaningResults")
                .field("generation", generation)
                .field("cards_len", &cards.len())
                .finish(),
            Self::NotKept(why) => f.debug_tuple("NotKept").field(why).finish(),
            Self::NotSaved(why) => f.debug_tuple("NotSaved").field(why).finish(),
            Self::Gone(id) => f.debug_tuple("Gone").field(id).finish(),
            Self::CannotRead(why) => f.debug_tuple("CannotRead").field(why).finish(),
            Self::ToggleRequested {
                activation_token,
                pressed_at_ms,
            } => f
                .debug_struct("ToggleRequested")
                .field("has_token", &activation_token.is_some())
                .field("pressed_at_ms", pressed_at_ms)
                .finish(),
            #[cfg(target_os = "linux")]
            Self::KeyRepeat(pair) => f.debug_tuple("KeyRepeat").field(pair).finish(),
            Self::Content {
                id,
                plain_only,
                purpose,
                content,
            } => f
                .debug_struct("Content")
                .field("id", id)
                .field("plain_only", plain_only)
                .field("purpose", purpose)
                .field("content", content)
                .finish(),
            Self::Due(timer) => f.debug_tuple("Due").field(timer).finish(),
            Self::FullTextPreviewLoaded { id, text, .. } => f
                .debug_struct("FullTextPreviewLoaded")
                .field("id", id)
                .field("text_len", &text.len())
                .finish(),
            Self::FullImagePreviewLoaded { id, bytes } => f
                .debug_struct("FullImagePreviewLoaded")
                .field("id", id)
                .field("bytes_len", &bytes.len())
                .finish(),
            Self::StatusUpdated {
                sync_active, peers, ..
            } => f
                .debug_struct("StatusUpdated")
                .field("sync_active", sync_active)
                .field("peers_len", &peers.len())
                .finish_non_exhaustive(),
            Self::RetentionPreview {
                retention,
                expired_count,
                generation,
            } => f
                .debug_struct("RetentionPreview")
                .field("retention", retention)
                .field("expired_count", expired_count)
                .field("generation", generation)
                .finish(),
            Self::WaitersUpdated(waiters) => f
                .debug_struct("WaitersUpdated")
                .field("len", &waiters.len())
                .finish(),
            Self::FetchUpdate { id, state } => f
                .debug_struct("FetchUpdate")
                .field("id", id)
                .field("state", state)
                .finish(),
            Self::PhoneHostsReset {
                refresh_gen,
                targets,
            } => f
                .debug_struct("PhoneHostsReset")
                .field("refresh_gen", refresh_gen)
                .field("targets", targets)
                .finish(),
            Self::PhoneHostUpdated { refresh_gen, view } => f
                .debug_struct("PhoneHostUpdated")
                .field("refresh_gen", refresh_gen)
                .field("view", view)
                .finish(),
            Self::PhoneTokenCreated {
                action_gen,
                target,
                host_name,
                token,
                ..
            } => f
                .debug_struct("PhoneTokenCreated")
                .field("action_gen", action_gen)
                .field("target", target)
                .field("host_name", host_name)
                .field("token", token)
                .field("setup_url", &"[REDACTED]")
                .finish(),
            Self::PhoneTokenRevoked {
                action_gen,
                target,
                token_id,
            } => f
                .debug_struct("PhoneTokenRevoked")
                .field("action_gen", action_gen)
                .field("target", target)
                .field("token_id", token_id)
                .finish(),
            Self::PhoneActionError {
                action_gen,
                message,
            } => f
                .debug_struct("PhoneActionError")
                .field("action_gen", action_gen)
                .field("message", message)
                .finish(),
            Self::FatalError(message) => f.debug_tuple("FatalError").field(message).finish(),
        }
    }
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
    pub(crate) fn spawn(
        data_dir: PathBuf,
        device_id: DeviceId,
        clock: Arc<dyn Clock>,
        net: Net,
    ) -> std::io::Result<Self> {
        Self::spawn_inner(data_dir, device_id, clock, net, None)
    }

    #[cfg(test)]
    pub(crate) fn spawn_with_busy_wait(
        data_dir: PathBuf,
        device_id: DeviceId,
        clock: Arc<dyn Clock>,
        net: Net,
        busy_wait: Option<Duration>,
    ) -> std::io::Result<Self> {
        Self::spawn_inner(data_dir, device_id, clock, net, busy_wait)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "home(spawn): ShelfWorker owns and cleanly joins its single background thread on Drop"
    )]
    fn spawn_inner(
        data_dir: PathBuf,
        device_id: DeviceId,
        clock: Arc<dyn Clock>,
        net: Net,
        busy_wait: Option<Duration>,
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
                if let Some(mut worker) = Worker::open_with_busy_wait(
                    data_dir, device_id, clock, outbox, inbox, net, busy_wait,
                ) {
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
    #[cfg(test)]
    fn open(
        data_dir: PathBuf,
        device_id: DeviceId,
        clock: Arc<dyn Clock>,
        out: Outbox,
        inbox: Sender<WorkerCommand>,
        net: Net,
    ) -> Option<Self> {
        Self::open_with_busy_wait(data_dir, device_id, clock, out, inbox, net, None)
    }

    fn open_with_busy_wait(
        data_dir: PathBuf,
        device_id: DeviceId,
        clock: Arc<dyn Clock>,
        out: Outbox,
        inbox: Sender<WorkerCommand>,
        net: Net,
        busy_wait: Option<Duration>,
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
        if let Some(wait) = busy_wait
            && let Err(err) = store.set_busy_wait_for_test(wait)
        {
            out.send(WorkerEvent::FatalError(format!(
                "Shelf could not set test busy timeout: {err}"
            )));
            return None;
        }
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
            WorkerCommand::RefreshPhonePairing { refresh_gen } => {
                self.refresh_phone_pairing(refresh_gen);
            }
            WorkerCommand::MintPhoneToken {
                action_gen,
                target,
                name,
            } => self.mint_phone_token(action_gen, target, name),
            WorkerCommand::RevokePhoneToken {
                action_gen,
                target,
                token_id,
            } => {
                self.revoke_phone_token(action_gen, target, token_id);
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
            card.attestation_label = match actor.attestation {
                ActorAttestation::Observed => None,
                ActorAttestation::HarnessClaimed => Some("claimed by harness".to_owned()),
                ActorAttestation::SelfDeclared => Some("self-declared".to_owned()),
                ActorAttestation::PeerAsserted => Some(if card.away.is_some() {
                    "peer-reported".to_owned()
                } else {
                    let m = crate::model::sanitize_label(
                        card.machine.as_deref().unwrap_or("another device"),
                    );
                    format!("reported by {}", crate::model::isolate_ltr(&m))
                }),
            };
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
