//! What Shelf is showing and what each key, click, clip and answer does to it.

mod caches;
mod filters;
mod navigation;
mod settings;
mod worker_events;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rune::{
    AppHandle, DisplayTarget, Image, ImageCache, OverlayPlacement, TextEdit, Tx, WakeKey, Waker,
};
use shelf_core::{AgentPolicy, Clock, ParsedQuery, SystemClock};
use shelf_platform::{CaretBounds, ClipboardBackend, FakePlatform};
use shelf_protocol::{ClipTrailSummary, CodeLanguage, FetchState, ItemId};
use shelf_store::{HistoryRetention, MemIndex};
use shelf_sync::PairingRequest;

use crate::aim::{Act, Aim};
use crate::capture::Capture;
use crate::desktop::Desktop;
use crate::filters::{FilterEvent, FilterState};
use crate::list::{ResultList, Slot};
use crate::menu::CardMenu;
use crate::model::{CardItem, SharedSpans};
use crate::notice::Notice;
use crate::pictures::Pictures;
use crate::press::Commands;
use crate::theme::{
    CARET_GAP, NOTICE_HEIGHT, NOTICE_WIDTH, PREVIEW_HEIGHT, SHELF_HEIGHT, STACK_HEIGHT, STACK_WIDTH,
};
use crate::timings::{Timings, Wait};
#[cfg(debug_assertions)]
use crate::turns::Turns;
use crate::worker::{
    ActivePhonePairing, Peer, PhoneHostTarget, PhoneHostView, Search, ShelfWorker, Timer,
    WorkerCommand,
};

use caches::{
    CardCache, CardRenderCache, ExtraFactsCache, PlacedPanel, PrefetchCache, PreviewCache,
    SpanCache,
};
pub(crate) use caches::{CardStrings, SpanSlot, SpanTarget};
use filters::{MIN_MEANING_QUERY_CHARS, looks_like_secret_query};

/// Decoded thumbnails held at once, unless more than this are on screen.
const MAX_THUMBS: usize = 32;
/// Decoded app icons held at once, unless more than this are on screen.
const MAX_ICONS: usize = 48;
/// Minimum interval between automatic background status refreshes on hotkey open (30 s).
const STATUS_REFRESH_INTERVAL_MS: u64 = 30_000;
/// Cards whose pictures stay ready while hidden, so the next open is complete on its first frame.
pub(super) const FIRST_SCREEN: usize = 14;
/// Clips loaded at a time on the way to the last one. Other work gets its turn in between.
pub(crate) const SLICE: usize = 1_000;
/// Delay after hiding before idle caches, GPU budget and SQLite scratch pages are evicted.
const IDLE_EVICT_AFTER_MS: u64 = 9_000;
/// Delay after hiding before reopening resets scroll position and selection to the newest clip.
pub(crate) const REOPEN_RESET_AFTER_MS: u64 = 60_000;
/// Rune wake key for post-hide idle eviction.
const IDLE_EVICT_WAKE_KEY: WakeKey = WakeKey::new(0x5348_454C_4600_0001);
/// How long the keyboard may be away before another window has it for good. A system menu gives it
/// back within this, and so do `wl-copy` and `wl-paste`, which take it for a moment to be allowed
/// to use the clipboard.
pub(super) const KEYBOARD_BACK_WITHIN_MS: u64 = 200;
/// How long to wait for the keyboard after asking for it, and how many times to ask again.
const KEYBOARD_COMES_WITHIN_MS: u64 = 250;
const KEYBOARD_ASKS: u8 = 6;
/// How often, and how many times, to look whether the shortcut that closes the shelf has come up.
const KEYS_HELD_MS: u64 = 20;
const KEYS_HELD_CHECKS: u8 = 50;
/// Safety cap when live key state confirms the shortcut key is still physically held (5 s).
const KEYS_HELD_MAX_CHECKS: u8 = 250;

/// What the window is doing.
///
/// The shelf opens when the person asks for it: the shortcut, `shelf toggle`, or another launch.
/// It closes when they ask again, press Escape with nothing left to undo, or paste, and when
/// another window takes the keyboard from it. That is all.
///
/// On Linux nothing says whether a window that takes the keyboard means to keep it. So there the
/// shelf waits a moment for it to come back. It never stays on screen without the keyboard, where
/// neither Escape nor a click elsewhere would remove it: it asks again a few times, then closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Panel {
    Closed,
    /// On screen without the keyboard: just shown, lending it to a menu, or just robbed of it.
    Waiting,
    /// On screen with the keyboard.
    Open,
    /// Taken off the screen. The keyboard has not gone to another window yet.
    Closing,
    /// A small bar with one line, shown without taking the keyboard from the app in front.
    NoticeBar,
}

/// How Shelf arranges clips on screen (`⌘\` toggles between Strip and Stack).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ViewMode {
    #[default]
    Strip,
    Stack,
}

impl ViewMode {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Strip => "Strip",
            Self::Stack => "Stack",
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Strip => "strip",
            Self::Stack => "stack",
        }
    }

    pub(crate) fn from_setting(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "stack" => Self::Stack,
            // Legacy `"river"` settings migrate cleanly to `Strip`.
            _ => Self::Strip,
        }
    }

    pub(crate) const fn next(self) -> Self {
        match self {
            Self::Strip => Self::Stack,
            Self::Stack => Self::Strip,
        }
    }
}

/// Settings category page shown beside the rail (wide) or under the top tabs (compact).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SettingsPage {
    #[default]
    General,
    History,
    Agents,
    Devices,
}

impl SettingsPage {
    pub(crate) const ALL: [Self; 4] = [Self::General, Self::History, Self::Agents, Self::Devices];

    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::History => "History",
            Self::Agents => "Agents",
            Self::Devices => "Devices",
        }
    }

    #[must_use]
    pub(crate) const fn key(self) -> &'static str {
        match self {
            Self::General => "settings-page-general",
            Self::History => "settings-page-history",
            Self::Agents => "settings-page-agents",
            Self::Devices => "settings-page-devices",
        }
    }

    #[must_use]
    pub(crate) fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|page| page.key() == key)
    }

    #[must_use]
    pub(crate) const fn next(self) -> Self {
        match self {
            Self::General => Self::History,
            Self::History => Self::Agents,
            Self::Agents => Self::Devices,
            Self::Devices => Self::General,
        }
    }

    #[must_use]
    pub(crate) const fn prev(self) -> Self {
        match self {
            Self::General => Self::Devices,
            Self::History => Self::General,
            Self::Agents => Self::History,
            Self::Devices => Self::Agents,
        }
    }
}

/// Two-step inline confirmation state before revoking an active phone token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingPhoneRevoke {
    pub(crate) target: PhoneHostTarget,
    pub(crate) token_id: String,
    pub(crate) token_name: String,
}

/// Why the panel is being hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CloseReason {
    /// Explicit close by the person (Escape or toggle): restore focus to the previous app.
    User,
    /// Paste flow: `apply_paste_content` handles target activation itself.
    Paste,
    /// External dismissal (focus moved elsewhere, URL opened, or keyboard never arrived).
    External,
}

/// Where a paste has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Paste {
    /// Waiting for the clip's bytes. The panel is still up.
    Loading { id: ItemId, plain_only: bool },
    /// On the clipboard, panel gone, waiting for the target app to have the keyboard.
    Leaving {
        id: ItemId,
        target: Option<i32>,
        checks_left: u8,
        started_ms: u64,
        deadline_ms: u64,
        may_press_keys: bool,
    },
}

/// The clipboard as it was when a copy was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClipboardMark {
    /// What the system counts. It counts every copy at once.
    Counted(i64),
    /// How many copies Shelf heard of, where the system does not count. News of Shelf's own comes
    /// late, and is then taken for somebody else's.
    Heard(u64),
}

/// A copy waiting for its content.
#[derive(Debug, Clone, Copy)]
pub(super) struct Copying {
    id: ItemId,
    plain_only: bool,
    /// Copying anything else in the meantime calls it off.
    mark: ClipboardMark,
    /// Panel open generation when the copy was requested so a late copy never closes a reopened shelf.
    open_gen: u64,
}

/// A clip that can still be brought back.
#[derive(Debug)]
pub(super) struct Deleted {
    id: ItemId,
    /// Its place on the strip, unless it was no longer there.
    slot: Option<Slot>,
    until_ms: u64,
}

/// Which readings of the store are under way.
#[derive(Debug, Default)]
pub(super) struct Readings {
    /// Counts searches. Answers to older ones are ignored.
    generation: u64,
    /// The current search has not answered yet, so what is on screen may not match it.
    awaiting: bool,
    refreshing: bool,
    /// Something changed while a reading was under way.
    stale: bool,
    loading_more: bool,
    /// End was pressed before the last clip had been loaded.
    seeking_end: bool,
    searched: Option<Search>,
}

/// Whether a fetch ended without the content.
pub(super) const fn has_failed(state: &FetchState) -> bool {
    matches!(
        state,
        FetchState::Gone | FetchState::Changed | FetchState::Failed { .. }
    )
}

/// Debounced semantic query waiting for `Timer::MeaningSearch` and settled exact results.
#[derive(Debug, Clone)]
pub(super) struct PendingMeaningQuery {
    generation: u64,
    query: String,
    filter: Box<ParsedQuery>,
    timer_fired: bool,
}

/// Top-level Shelf desktop application state.
pub(crate) struct ShelfState {
    pub(crate) panel: Panel,
    pub(crate) previous_app_pid: Option<i32>,
    pub(crate) search_edit: TextEdit,
    pub(crate) filters: FilterState,
    pub(crate) list: ResultList,
    pub(crate) total_active: u64,
    pub(crate) now_ms: u64,
    /// Cards overlapping the strip's viewport.
    pub(crate) on_screen: Range<usize>,
    pub(crate) thumbs: Pictures,
    pub(crate) icons: Pictures,
    pub(crate) image_cache: Option<ImageCache>,
    pub(crate) preview_open: bool,
    pub(crate) preview_full_text: Option<Rc<str>>,
    pub(crate) preview_spans: Option<SharedSpans>,
    pub(crate) preview_image: Option<Image>,
    pub(crate) preview_trail: Option<ClipTrailSummary>,
    pub(crate) preview_staleness: Option<String>,
    /// Precomputed wrapped visual line count for `preview_full_text`.
    pub(crate) preview_visual_lines: Option<usize>,
    /// True while the inline `Reveal characters` display toggle is active in Preview.
    pub(crate) reveal_hidden_chars: bool,
    /// Item ID most recently written to the live OS clipboard by Shelf (for object shadow cue).
    pub(crate) on_clipboard_id: Option<ItemId>,
    on_clipboard_mark: Option<ClipboardMark>,
    /// Shared SIMD in-memory search index populated by `ShelfWorker` on startup.
    pub(crate) mem_index: Option<Arc<RwLock<MemIndex>>>,
    /// Exact total hits from the most recent `MemIndex` search.
    pub(crate) match_count: Option<usize>,
    pub(crate) match_oldest_ms: Option<u64>,
    pub(crate) match_newest_ms: Option<u64>,
    pub(crate) saved_count: usize,
    pub(crate) top_apps: Vec<(String, usize)>,
    pub(crate) top_sites: Vec<(String, usize)>,
    pub(crate) top_langs: Vec<(CodeLanguage, usize)>,
    pub(crate) top_devices: Vec<(String, usize)>,
    pub(crate) highlight_terms: Vec<String>,
    /// True when the indexed history contains at least one clip originating on another device.
    pub(crate) has_other_device_clips: bool,
    /// Frontmost app name when Shelf opened (for the opt-in "In <App>" filter chip in Wave 3B).
    pub(crate) invoked_app_name: Option<String>,
    /// Focused text caret bounds captured on open (for Wave 3B's Caret Stack).
    pub(crate) last_caret_bounds: Option<CaretBounds>,
    /// Active layout mode (`Strip` or `Stack`), toggled with `⌘\`.
    pub(crate) view_mode: ViewMode,
    /// Monotonic generation bumped on each local `set_view_mode` so stale `StatusUpdated` events
    /// never clobber a newer user toggle.
    view_mode_gen: u64,
    pub(crate) settings_open: bool,
    pub(crate) settings_page: SettingsPage,
    pub(crate) settings_rail_mode: Cell<bool>,
    pub(crate) last_text_scale: Cell<f32>,
    pending_settings_refocus: Cell<bool>,
    pending_stack_reanchor: Cell<bool>,
    pub(crate) agent_policy: AgentPolicy,
    pub(crate) agent_reads_1h: u64,
    pub(crate) active_waiters: Vec<shelf_cli::ipc::ActiveWaiter>,
    pub(crate) accessibility_granted: bool,
    pub(crate) login_item_enabled: bool,
    pub(crate) peers: Vec<Peer>,
    pub(crate) sync_active: bool,
    pub(crate) phone_hosts: Vec<PhoneHostView>,
    pub(crate) phone_selected_target: Option<PhoneHostTarget>,
    pub(crate) phone_loading: bool,
    pub(crate) phone_busy: bool,
    pub(crate) phone_error: Option<String>,
    pub(crate) phone_pairing: Option<ActivePhonePairing>,
    pub(crate) pending_phone_revoke: Option<PendingPhoneRevoke>,
    phone_pending_targets: Vec<PhoneHostTarget>,
    /// Monotonic generation guarding phone-host probe resets and updates against stale replies.
    pub(crate) phone_refresh_gen: u64,
    /// Monotonic generation guarding phone-token mint/revoke replies against closed or switched views.
    pub(crate) phone_action_gen: u64,
    /// Websites are asked for their icons, and the icons are shown.
    pub(crate) show_site_icons: bool,
    /// Local-only retention window for unsaved clips (starred clips always stay).
    pub(crate) history_retention: HistoryRetention,
    /// Monotonic generation guarding persisted `ApplyRetention` / `StatusUpdated` replies.
    retention_gen: u64,
    /// Monotonic generation guarding in-flight `PreviewRetention` replies, separate from
    /// `retention_gen` so cancelling a preview never suppresses legitimate `StatusUpdated` events.
    retention_preview_gen: u64,
    /// Pending inline confirmation `(target_retention, expired_count)` when shortening retention.
    pub(crate) pending_retention_confirm: Option<(HistoryRetention, u64)>,
    /// Whether gentle AC-power screenshot OCR indexing is enabled.
    pub(crate) sense_ocr_enabled: bool,
    sense_ocr_gen: u64,
    /// Whether local semantic meaning search is enabled.
    pub(crate) sense_meaning_search: bool,
    sense_meaning_gen: u64,
    /// Number of clips currently cached in local `item_vectors`.
    pub(crate) vectors_indexed: u64,
    pub(crate) notice: Option<Notice>,
    pub(crate) worker: Option<ShelfWorker>,
    capture: Option<Capture>,
    pub(crate) app_handle: Option<AppHandle<Self>>,
    pub(crate) desktop: Desktop,
    pub(crate) clock: Arc<dyn Clock>,
    notice_number: u64,
    notice_since_ms: u64,
    /// Still to be said, when there is room for it and somebody to read it.
    unsaid: Vec<Notice>,
    pub(crate) timings: Timings,
    #[cfg(debug_assertions)]
    pub(crate) turns: Turns,
    readings: Readings,
    /// The search whose answer is on the strip.
    shown: Option<Search>,
    /// The person has moved the selection since the current search began.
    chose: bool,
    /// Keys whose clip has yet to be found or loaded, in the order they were pressed.
    waiting: Vec<(Act, Aim)>,
    paste: Option<Paste>,
    deleted: Vec<Deleted>,
    /// The latest word on each fetch under way, and on those that failed while the shelf was open.
    fetches: HashMap<ItemId, FetchState>,

    /// Return was pressed on a clip that is not here: which, plain or not, and when.
    paste_on_arrival: Option<(ItemId, bool, u64)>,
    copying: Option<Copying>,
    open_gen: u64,
    copies_heard: u64,
    /// Counts changes to what is on screen.
    views: u64,
    pub(crate) menu: Option<CardMenu>,
    pub(crate) pairing: Vec<PairingRequest>,
    shown_at_ms: u64,
    /// The clips that ⌘1 to ⌘9 paste, for as long as ⌘ is held and shows it. A clip that arrives
    /// meanwhile does not change them.
    numbered: Option<Vec<ItemId>>,
    /// Where key presses go now. A window taken off the screen can keep the keyboard for a moment.
    has_keyboard: bool,
    commands: Commands,
    /// The shortcut was pressed to close the shelf and has not come up yet. How many more times to
    /// look before closing all the same.
    closing: Option<u8>,
    /// Extra polls allowed up to [`KEYS_HELD_MAX_CHECKS`] when live key state confirms the
    /// shortcut key is still physically held down.
    closing_extra: u8,
    /// Counts the times the shelf began to wait for the keyboard. Timers of older ones are ignored.
    keyboard_waits: u64,
    /// How many more times to ask for it.
    keyboard_asks: u8,
    /// Cached local UTC offset in seconds east of UTC (zero SQLite calls on UI thread).
    local_utc_offset_secs: i64,
    /// Bounded cache of `Rc<CardItem>` reused across synchronous UI-thread searches.
    card_cache: CardCache,
    /// Bounded LRU cache of loaded preview payloads for instant back-and-forth stepping.
    preview_cache: PreviewCache,
    /// Monotonic revision bumped whenever `highlight_terms` changes.
    terms_rev: u64,
    /// Bounded LRU cache of merged syntax + search highlight spans.
    span_cache: RefCell<SpanCache>,
    /// Bounded LRU cache of per-card formatted strings (age, spoken, micro-fact, context label).
    card_render_cache: RefCell<CardRenderCache>,
    /// Bounded LRU cache of `shelf_core::preview_extra_facts` output.
    extra_facts_cache: RefCell<ExtraFactsCache>,
    /// Unix ms timestamp when deferred cold preview/prefetch requests flush after key repeat.
    hold_settle_at_ms: Option<u64>,
    /// Set when `StoreMutated` arrives while hidden so next `show_shelf()` refreshes.
    dirty_while_hidden: bool,
    /// Set when a mutation bumped recency or changed order while open, so `hide_shelf()` rebuilds
    /// the clean newest-first order for the next open (without disturbing cards while visible).
    order_changed: bool,
    /// Timestamp of the last `WorkerCommand::RefreshStatus` request (throttled to 30 s on open).
    last_status_refresh_ms: Cell<Option<u64>>,
    /// Deferred `RefreshStatus` requested during `show_shelf()` and flushed after `Wait::Open`
    /// settles so reopen `LoadCards`/`LoadPictures` never wait behind `reconcile_sync()`.
    pending_status_refresh: Cell<bool>,
    /// Last applied panel geometry for skipping redundant `handle.place()` calls.
    last_placed: Cell<Option<PlacedPanel>>,
    /// Multi-slot speculative paste payload LRU cache (`<= 8` items, `<= 8 MiB`).
    prefetched: PrefetchCache,
    /// In-flight `WorkerCommand::PrefetchContent` requests to avoid duplicates.
    prefetch_in_flight: HashSet<ItemId>,
    /// Unix ms timestamp when the panel was last hidden (used for the 60 s reopen reset window).
    hidden_at_ms: Option<u64>,
    /// Set when a query clear, reorder, new copy while hidden, or >= 60 s hide must reset the
    /// active scroll viewport back to the newest clip on next open.
    scroll_reset_pending: bool,
    /// Set when `evict_idle_caches` cleared facet caches while within the 60 s window so
    /// reopening restores facets without losing the user's scrolled list position.
    facets_evicted_while_hidden: bool,
    /// Unix ms timestamp when idle caches should be evicted while hidden.
    idle_evict_at_ms: Option<u64>,
    /// Next offset when paginating directly from `MemIndex`.
    mem_next_offset: Option<usize>,
    /// Monotonic generation guarding async `MeaningResults` replies against stale queries.
    pub(crate) meaning_gen: u64,
    /// Deduplicated semantic hits currently appended below exact matches in `self.list`.
    pub(crate) meaning_hits: Vec<CardItem>,
    /// Debounced query waiting for `Timer::MeaningSearch`.
    pending_meaning_query: Option<PendingMeaningQuery>,
    /// In-memory record of the last abandoned search query and close timestamp in unix ms.
    last_failed_search: Option<(String, u64)>,
    /// Whether the user picked a clip (paste or copy) during the current open session.
    picked_in_open: bool,
}

impl std::fmt::Debug for ShelfState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShelfState")
            .field("panel", &self.panel)
            .field("clips", &self.list.len())
            .field("selected", &self.list.selected())
            .field("filters", &self.filters)
            .finish_non_exhaustive()
    }
}

impl Default for ShelfState {
    fn default() -> Self {
        Self::headless_base()
    }
}

impl ShelfState {
    /// Clean state used by headless fixture scenes (`--snap` / `--tree`).
    #[must_use]
    pub(crate) fn headless_base() -> Self {
        Self {
            panel: Panel::Open,
            previous_app_pid: None,
            search_edit: TextEdit::new(""),
            filters: FilterState::default(),
            list: ResultList::default(),
            total_active: 0,
            now_ms: 0,
            on_screen: 0..FIRST_SCREEN,
            thumbs: Pictures::new(MAX_THUMBS),
            icons: Pictures::new(MAX_ICONS),
            image_cache: None,
            preview_open: false,
            preview_full_text: None,
            preview_spans: None,
            preview_image: None,
            preview_trail: None,
            preview_staleness: None,
            preview_visual_lines: None,
            reveal_hidden_chars: false,
            on_clipboard_id: None,
            on_clipboard_mark: None,
            mem_index: None,
            match_count: None,
            match_oldest_ms: None,
            match_newest_ms: None,
            saved_count: 0,
            top_apps: Vec::new(),
            top_sites: Vec::new(),
            top_langs: Vec::new(),
            top_devices: Vec::new(),
            highlight_terms: Vec::new(),
            has_other_device_clips: false,
            invoked_app_name: None,
            last_caret_bounds: None,
            view_mode: ViewMode::default(),
            view_mode_gen: 0,
            settings_open: false,
            settings_page: SettingsPage::default(),
            settings_rail_mode: Cell::new(true),
            last_text_scale: Cell::new(1.0),
            pending_settings_refocus: Cell::new(false),
            pending_stack_reanchor: Cell::new(false),
            agent_policy: AgentPolicy::default(),
            agent_reads_1h: 0,
            active_waiters: Vec::new(),
            accessibility_granted: true,
            login_item_enabled: false,
            peers: Vec::new(),
            sync_active: false,
            phone_hosts: Vec::new(),
            phone_selected_target: None,
            phone_loading: false,
            phone_busy: false,
            phone_error: None,
            phone_pairing: None,
            pending_phone_revoke: None,
            phone_pending_targets: Vec::new(),
            phone_refresh_gen: 0,
            phone_action_gen: 0,
            show_site_icons: true,
            history_retention: HistoryRetention::Forever,
            retention_gen: 0,
            retention_preview_gen: 0,
            pending_retention_confirm: None,
            sense_ocr_enabled: true,
            sense_ocr_gen: 0,
            sense_meaning_search: true,
            sense_meaning_gen: 0,
            vectors_indexed: 0,
            notice: None,
            worker: None,
            capture: None,
            app_handle: None,
            desktop: Desktop::fake(&FakePlatform::new()),
            clock: Arc::new(SystemClock),
            notice_number: 0,
            notice_since_ms: 0,
            unsaid: Vec::new(),
            #[cfg(debug_assertions)]
            turns: Turns::default(),
            timings: Timings::default(),
            readings: Readings::default(),
            shown: None,
            chose: false,
            waiting: Vec::new(),
            paste: None,
            deleted: Vec::new(),
            fetches: HashMap::new(),

            paste_on_arrival: None,
            copying: None,
            open_gen: 0,
            copies_heard: 0,
            views: 0,
            menu: None,
            pairing: Vec::new(),
            shown_at_ms: 0,
            numbered: None,
            has_keyboard: false,
            commands: Commands::default(),
            closing: None,
            closing_extra: 0,
            keyboard_waits: 0,
            keyboard_asks: 0,
            local_utc_offset_secs: 0,
            card_cache: CardCache::default(),
            preview_cache: PreviewCache::default(),
            terms_rev: 0,
            span_cache: RefCell::new(SpanCache::default()),
            card_render_cache: RefCell::new(CardRenderCache::default()),
            extra_facts_cache: RefCell::new(ExtraFactsCache::default()),
            hold_settle_at_ms: None,
            dirty_while_hidden: false,
            order_changed: false,
            last_status_refresh_ms: Cell::new(None),
            pending_status_refresh: Cell::new(false),
            last_placed: Cell::new(None),
            prefetched: PrefetchCache::default(),
            prefetch_in_flight: HashSet::new(),
            hidden_at_ms: None,
            scroll_reset_pending: false,
            facets_evicted_while_hidden: false,
            idle_evict_at_ms: None,
            mem_next_offset: None,
            meaning_gen: 0,
            meaning_hits: Vec::new(),
            pending_meaning_query: None,
            last_failed_search: None,
            picked_in_open: false,
        }
    }

    /// Live desktop state connected to [`ShelfWorker`] and [`AppHandle`].
    #[must_use]
    pub(crate) fn live(
        worker: ShelfWorker,
        app_handle: AppHandle<Self>,
        start_visible: bool,
    ) -> Self {
        let mut s = Self::headless_base();
        s.panel = if start_visible {
            Panel::Waiting
        } else {
            Panel::Closed
        };
        let (desktop, clipboard) = Desktop::native();
        s.desktop = desktop;
        s.start_capture(clipboard, &worker);
        s.worker = Some(worker);
        s.app_handle = Some(app_handle);
        s.start_search();
        s
    }

    /// Reads the clipboard on a thread of its own and hands each copy to `worker`.
    pub(crate) fn start_capture(
        &mut self,
        clipboard: Box<dyn ClipboardBackend>,
        worker: &ShelfWorker,
    ) {
        let send = worker.sender();
        match Capture::spawn(clipboard, move |read| {
            send(match read {
                Ok(snap) => WorkerCommand::IngestSnapshot(snap),
                Err(err) => WorkerCommand::CouldNotRead(err.to_string()),
            });
        }) {
            Ok(capture) => self.capture = Some(capture),
            Err(err) => self.say(Notice::Fatal(format!("Shelf cannot see copies: {err}"))),
        }
    }

    /// Wires Rune's [`Waker`] into both [`ImageCache`] and [`ShelfWorker`].
    pub(crate) fn setup(&mut self, waker: Waker) {
        self.image_cache = Some(ImageCache::new(waker.clone()));
        if let Some(ref worker) = self.worker {
            worker.set_waker(waker);
        }
        if self.is_open() {
            self.place_panel();
            self.expect_keyboard();
        }
    }

    /// A monitor was added, removed, moved or scaled.
    pub(crate) fn on_displays_changed(&self) {
        self.last_placed.set(None);
        self.place_panel();
    }

    /// Whether the shelf is, or is about to be, on screen.
    pub(crate) fn is_open(&self) -> bool {
        matches!(self.panel, Panel::Waiting | Panel::Open)
    }

    /// Nothing has been read yet, so an empty strip does not mean an empty history.
    pub(crate) const fn is_opening(&self) -> bool {
        self.worker.is_some()
            && self.shown.is_none()
            && !matches!(self.notice, Some(Notice::Fatal(_)))
    }

    /// Something was copied. Reading it can take seconds, so another thread does that.
    pub(crate) fn on_clipboard_change(&mut self) {
        self.copies_heard += 1;
        if matches!(
            self.on_clipboard_mark,
            Some(ClipboardMark::Counted(v)) if self.desktop.clipboard_version() != Some(v)
        ) {
            self.on_clipboard_id = None;
            self.on_clipboard_mark = None;
        }
        if let Some(ref capture) = self.capture {
            capture.look();
        }
    }

    /// No search or reading is under way, and no key waits for its clip.
    #[cfg(test)]
    pub(crate) const fn is_settled(&self) -> bool {
        let r = &self.readings;
        !(r.awaiting || r.refreshing || r.loading_more)
            && self.waiting.is_empty()
            && self.copying.is_none()
    }

    // Saying things.

    fn say(&mut self, notice: Notice) {
        let lasts_ms = notice.lasts_ms();
        self.say_for(notice, lasts_ms);
    }

    fn say_for(&mut self, notice: Notice, lasts_ms: Option<u64>) {
        if self.notice.as_ref() != Some(&notice) {
            self.take_notice_down();
        }
        self.unsaid.retain(|n| *n != notice);
        self.notice_number += 1;
        if let Some(after_ms) = lasts_ms {
            self.start_timer(Timer::NoticeDone(self.notice_number), after_ms);
        }
        self.notice_since_ms = self.clock.now_unix_ms();
        self.notice = Some(notice);
    }

    /// Says something nobody asked about, also when the shelf is closed.
    fn tell(&mut self, notice: Notice, tx: &mut Tx) {
        if self.is_open() {
            self.say(notice);
        } else if cfg!(target_os = "macos") {
            self.show_notice_bar(notice, tx);
        } else {
            // A bar would take the keyboard here, just when the person is about to use it.
            match notice {
                Notice::PasteYourself | Notice::MayNotPressKeys => self.desktop.ask_to_paste(),
                Notice::Copied => {}
                notice => self.say_when_open(notice),
            }
        }
    }

    /// Says it now if the shelf is open, and otherwise when it next is.
    fn say_when_open(&mut self, notice: Notice) {
        if self.is_open() {
            self.say(notice);
        } else if !self.unsaid.contains(&notice) {
            self.unsaid.push(notice);
        }
    }

    fn notice_may_go(&self) -> bool {
        let now = self.clock.now_unix_ms();
        let up_ms = now.saturating_sub(self.notice_since_ms);
        self.notice.as_ref().is_none_or(|n| n.may_go(up_ms))
    }

    /// Makes room. What has yet to be read is said again later.
    fn take_notice_down(&mut self) {
        let was_read = self.notice_may_go();
        if let Some(notice) = self.notice.take().filter(|_| !was_read)
            && !self.unsaid.contains(&notice)
        {
            self.unsaid.push(notice);
        }
    }

    /// The person did something else, or the notice has been up long enough. What waited to be said
    /// comes next.
    pub(crate) fn dismiss_notice(&mut self, tx: &mut Tx) {
        if !self.notice_may_go() {
            return;
        }
        self.notice = None;
        if self.panel == Panel::NoticeBar {
            self.panel = Panel::Closed;
            if let Some(ref handle) = self.app_handle {
                handle.hide();
            }
        }
        if !self.unsaid.is_empty() && (self.is_open() || cfg!(target_os = "macos")) {
            let next = self.unsaid.remove(0);
            self.tell(next, tx);
        }
    }

    /// Says something after the panel has gone, without taking the keyboard: the person is about
    /// to press the paste keys in the app they came from.
    fn show_notice_bar(&mut self, notice: Notice, tx: &mut Tx) {
        self.say(notice);
        self.panel = Panel::NoticeBar;
        self.place_panel();
        if let Some(ref handle) = self.app_handle {
            handle.show();
        }
        if let Some(notice) = &self.notice {
            tx.announce(notice.text(), rune::LiveRegion::Assertive);
        }
    }

    // Opening and closing.

    /// Opens or closes the shelf, with the desktop's token for taking the keyboard if it gave one.
    pub(crate) fn toggle_shelf(&mut self, activation_token: Option<String>, tx: &mut Tx) {
        self.now_doing("opening or closing");
        if self.is_open() {
            self.hide_shelf(tx);
        } else {
            self.show_shelf(activation_token, tx);
        }
    }

    /// Something ran `shelf toggle`: a person or a script, each time meaning it, or a key at
    /// `pressed_at_ms`, which may be the last one still held.
    ///
    /// Closing for a key waits until it comes up, if Shelf can see that it is down. The keyboard
    /// would otherwise change hands with the key still down, and the app behind would hear it.
    fn on_command(
        &mut self,
        token: Option<String>,
        pressed_at_ms: Option<u64>,
        tx: &mut Tx,
    ) -> bool {
        self.commands.see(self.desktop.key_moves());
        trace_lifecycle(&format!(
            "command of {pressed_at_ms:?}, {:?}",
            self.commands
        ));
        if pressed_at_ms.is_some_and(|at| !self.commands.is_new_press(at)) {
            trace_lifecycle("command ignored, the key is still held");
            self.closing = self.closing.map(|_| KEYS_HELD_CHECKS);
            return false;
        }
        if self.closing.take().is_some() {
            return false;
        }
        if self.panel == Panel::Open && pressed_at_ms.is_some() && self.commands.is_letter_down() {
            self.closing = Some(KEYS_HELD_CHECKS);
            self.closing_extra = KEYS_HELD_MAX_CHECKS - KEYS_HELD_CHECKS;
            self.start_timer(Timer::KeysHeld, KEYS_HELD_MS);
            return false;
        }
        self.toggle_shelf(token, tx);
        true
    }

    fn close_once_let_go(&mut self, tx: &mut Tx) -> bool {
        let Some(checks_left) = self.closing else {
            return false;
        };
        self.commands.see(self.desktop.key_moves());
        let letter_down = self.commands.is_letter_down();
        let keycodes = self.commands.tracked_keycodes();
        let physical_down = if keycodes.is_empty() {
            None
        } else {
            self.desktop.is_any_keycode_down(keycodes)
        };
        if !letter_down || physical_down == Some(false) {
            self.hide_shelf(tx);
            return true;
        }
        if checks_left == 0 {
            if physical_down == Some(true) && self.closing_extra > 0 {
                self.closing_extra -= 1;
                self.start_timer(Timer::KeysHeld, KEYS_HELD_MS);
                return false;
            }
            self.hide_shelf(tx);
            return true;
        }
        self.closing = Some(checks_left - 1);
        self.start_timer(Timer::KeysHeld, KEYS_HELD_MS);
        false
    }

    /// The keyboard came to the window or left it. See [`Panel`] for what that does.
    pub(crate) fn handle_focus_change(&mut self, focused: bool, tx: &mut Tx) {
        self.now_doing("a change of focus");
        trace_lifecycle(&format!("{:?}, keyboard {focused}", self.panel));
        self.has_keyboard = focused;
        match (self.panel, focused) {
            (Panel::Waiting, true) => self.panel = Panel::Open,
            (Panel::Open, false) if self.menu.is_some() => self.panel = Panel::Waiting,
            (Panel::Open, false) if self.desktop.is_linux() && self.closing.is_none() => {
                self.panel = Panel::Waiting;
                self.keyboard_asks = 0;
                self.wait_for_keyboard(KEYBOARD_BACK_WITHIN_MS);
            }
            (Panel::Open, false) => {
                self.hide_panel(tx, CloseReason::External);
                self.panel = Panel::Closed;
            }
            (Panel::Closing, false) => {
                self.panel = Panel::Closed;
                self.finish_paste(false, tx);
            }
            (Panel::Closed | Panel::NoticeBar, false) => self.finish_paste(false, tx),
            _ => {}
        }
    }

    /// The shelf has just been shown and has asked for the keyboard.
    fn expect_keyboard(&mut self) {
        if self.desktop.is_linux() {
            self.keyboard_asks = KEYBOARD_ASKS;
            self.wait_for_keyboard(KEYBOARD_COMES_WITHIN_MS);
        }
    }

    fn wait_for_keyboard(&mut self, within_ms: u64) {
        self.keyboard_waits += 1;
        self.start_timer(Timer::Keyboard(self.keyboard_waits), within_ms);
    }

    fn on_no_keyboard(&mut self, tx: &mut Tx) {
        if self.panel != Panel::Waiting || self.menu.is_some() {
            return;
        }
        if self.keyboard_asks == 0 {
            self.hide_panel(tx, CloseReason::External);
            return;
        }
        trace_lifecycle("asking for the keyboard again");
        self.keyboard_asks -= 1;
        #[cfg(target_os = "linux")]
        self.send(WorkerCommand::LeaveOverview);
        self.desktop.ask_for_keyboard();
        self.wait_for_keyboard(KEYBOARD_COMES_WITHIN_MS);
    }

    /// Shows the shelf on the active display. Panel reveal and focus happen first; metadata,
    /// keyboard watches and any needed search follow.
    fn show_shelf(&mut self, activation_token: Option<String>, tx: &mut Tx) {
        self.timings.start(Wait::Open);
        self.timings.start(Wait::OpenFrame);
        self.idle_evict_at_ms = None;
        tx.cancel_wake(IDLE_EVICT_WAKE_KEY);
        self.cancel_hold_settle(tx);
        let now_ms = self.clock.now_unix_ms();
        trace_lifecycle(&format!(
            "show_shelf (has_token={})",
            activation_token.as_deref().is_some_and(|t| !t.is_empty())
        ));
        self.previous_app_pid = self.desktop.front_pid();
        let hidden_for_ms = self
            .hidden_at_ms
            .take()
            .map_or(0, |at| now_ms.saturating_sub(at));
        let should_reset = self.scroll_reset_pending || hidden_for_ms >= REOPEN_RESET_AFTER_MS;
        if should_reset {
            self.run_reopen_reset(tx);
        }
        // Only query focused caret bounds in Stack mode where it positions the panel.
        self.last_caret_bounds = match self.view_mode {
            ViewMode::Stack => self
                .previous_app_pid
                .and_then(|pid| self.desktop.focused_caret_bounds(pid)),
            ViewMode::Strip => None,
        };
        // A paste still waiting for its app is over. It must not arrive in the panel or later.
        self.paste = None;
        self.open_gen = self.open_gen.wrapping_add(1);
        self.panel = Panel::Waiting;
        self.picked_in_open = false;
        self.shown_at_ms = now_ms;
        self.now_ms = now_ms;
        self.deleted.retain(|d| d.until_ms > now_ms);
        self.take_notice_down();
        if let Some(last) = self.deleted.last() {
            self.say_for(Notice::Deleted, Some(last.until_ms - now_ms));
        } else if !self.unsaid.is_empty() {
            let next = self.unsaid.remove(0);
            self.say(next);
        }

        // Watch raw keys before opening the window so X11 events are captured before focus lands.
        let sees_keys = self.desktop.watch_keys(true);
        self.commands.watch(sees_keys);
        self.place_panel();
        if let Some(ref handle) = self.app_handle {
            match activation_token.filter(|token| !token.is_empty()) {
                Some(token) => handle.activate(token),
                None => handle.open(),
            }
        }
        tx.focus("search-input", false);

        self.invoked_app_name = self
            .previous_app_pid
            .and_then(|pid| self.desktop.app_identity_for_pid(pid).map(|(_, name)| name));
        self.expect_keyboard();
        // Zero-work open: skip redundant search when the list is already warm and clean.
        if self.shown.is_none() || self.dirty_while_hidden {
            self.start_search();
            self.facets_evicted_while_hidden = false;
            if should_reset {
                self.reset_active_scroll(tx);
            }
        } else {
            if self.facets_evicted_while_hidden {
                self.facets_evicted_while_hidden = false;
                self.refresh_facets_from_mem_index();
            }
            self.settle_window();
            self.maybe_prefetch_selected();
        }
        let should_refresh_status = self
            .last_status_refresh_ms
            .get()
            .is_none_or(|at| now_ms.saturating_sub(at) >= STATUS_REFRESH_INTERVAL_MS);
        if should_refresh_status {
            self.pending_status_refresh.set(true);
        }
    }

    /// Hides the panel (never calling `[NSApp hide:]` so `.accessory()` + `nonactivating_panel` can
    /// always reveal cleanly) and restores focus to the previous app.
    pub(crate) fn hide_shelf(&mut self, tx: &mut Tx) {
        self.hide_panel(tx, CloseReason::User);
    }

    fn hide_panel(&mut self, tx: &mut Tx, reason: CloseReason) {
        trace_lifecycle("hide_shelf");
        let was_open = self.is_open();
        if was_open {
            self.timings.start(Wait::Close);
            self.timings.cancel(Wait::Open);
            self.timings.cancel(Wait::OpenFrame);
            self.timings.cancel(Wait::Step);
        }
        self.pending_status_refresh.set(false);
        if reason != CloseReason::Paste {
            self.timings.cancel(Wait::Paste);
        }
        self.panel = match self.panel {
            Panel::Open => Panel::Closing,
            _ => Panel::Closed,
        };
        if let Some(ref handle) = self.app_handle {
            handle.hide();
        }
        if reason == CloseReason::User
            && let Some(pid) = self.previous_app_pid
        {
            self.desktop.activate(pid);
        }
        if was_open {
            self.timings.end(Wait::Close);
        }

        self.closing = None;
        self.closing_extra = 0;
        self.commands.see(self.desktop.key_moves());
        self.commands.watch(false);
        self.desktop.watch_keys(false);
        self.numbered = None;
        if self.menu.is_some() {
            self.close_menu(tx);
        }
        self.paste = None;
        self.paste_on_arrival = None;
        self.cancel_hold_settle(tx);
        self.prefetched.clear();
        self.prefetch_in_flight.clear();
        // What was so then may not be when it is next asked for.
        self.fetches.retain(|_, state| !has_failed(state));
        self.clear_preview_state();
        self.settings_open = false;
        self.cancel_retention_preview();
        self.clear_phone_pairing();
        self.take_notice_down();

        // Cheap query/filter clear now so hidden-store mutations match against the clean view.
        // Rewinding scroll/selection is deferred until the panel stays hidden >= 60 s (or when a
        // query clear, reorder, or new copy while hidden explicitly demands returning to the top).
        let now_ms = self.clock.now_unix_ms();
        self.hidden_at_ms = Some(now_ms);
        let typed = self.search_edit.text.trim();
        let should_arm_miss = reason != CloseReason::Paste
            && !self.picked_in_open
            && self.list.exact_len() == 0
            && typed.chars().count() >= MIN_MEANING_QUERY_CHARS
            && !looks_like_secret_query(typed);
        if should_arm_miss {
            self.last_failed_search = Some((typed.to_owned(), now_ms));
        } else {
            self.last_failed_search = None;
        }
        self.picked_in_open = false;
        self.reset_meaning_results();
        let had_query = self.filters.is_narrowed() || !self.search_edit.text.is_empty();
        if had_query || self.order_changed {
            self.order_changed = false;
            self.dirty_while_hidden = true;
            self.scroll_reset_pending = true;
        }
        self.filters.apply(FilterEvent::ResetAll);
        self.search_edit = TextEdit::new("");

        self.idle_evict_at_ms = Some(now_ms.saturating_add(IDLE_EVICT_AFTER_MS));
        tx.wake_after_key(
            IDLE_EVICT_WAKE_KEY,
            Duration::from_millis(IDLE_EVICT_AFTER_MS),
        );
    }

    /// Tracks the system text scale observed during view rendering so `place_panel` sizes
    /// preview windows accurately without relying on a hardcoded `1.0`.
    pub(crate) fn set_text_scale(&self, scale: f32) {
        if scale.is_finite()
            && scale > 0.0
            && (self.last_text_scale.replace(scale) - scale).abs() > f32::EPSILON
            && self.view_mode == ViewMode::Stack
            && !self.settings_open
            && !self.preview_open
        {
            self.pending_stack_reanchor.set(true);
        }
    }

    /// Tracks whether Settings is currently laid out with a side rail (`true`) or top tabs (`false`).
    pub(crate) fn set_settings_rail_mode(&self, use_rail: bool) {
        if self.settings_rail_mode.replace(use_rail) != use_rail && self.settings_open {
            self.pending_settings_refocus.set(true);
        }
    }

    /// Returns the Settings page with an actionable fix, if any.
    #[must_use]
    pub(crate) fn settings_attention_page(&self) -> Option<SettingsPage> {
        if !self.pairing.is_empty() {
            Some(SettingsPage::Devices)
        } else if cfg!(target_os = "macos") && !self.accessibility_granted {
            Some(SettingsPage::General)
        } else {
            None
        }
    }

    /// Scroll container key for the active layout's clip list.
    #[must_use]
    pub(crate) const fn list_scroll_key(&self) -> &'static str {
        match self.view_mode {
            ViewMode::Stack => "stack-list",
            ViewMode::Strip => "strip",
        }
    }

    fn reset_active_scroll(&self, tx: &mut Tx) {
        tx.scroll_to_instant(self.list_scroll_key(), 0.0, 0.0);
    }

    /// Rewinds selection, loaded pages, and scroll offset back to the newest clip on open.
    fn run_reopen_reset(&mut self, tx: &mut Tx) {
        self.scroll_reset_pending = false;
        let had_query = self.filters.is_narrowed() || !self.search_edit.text.is_empty();
        self.filters.apply(FilterEvent::ResetAll);
        self.search_edit = TextEdit::new("");
        self.chose = false;
        self.list.rewind();
        self.on_screen = 0..self.on_screen.len();
        self.reset_active_scroll(tx);
        if had_query || self.order_changed {
            self.order_changed = false;
            self.dirty_while_hidden = true;
        }
    }

    /// A frame of this state is on its way to the screen.
    pub(crate) fn on_drawn(&self) {
        if !self.is_open() {
            return;
        }
        self.timings.end(Wait::OpenFrame);
        self.timings.end(Wait::Step);
        if !self.readings.awaiting {
            self.timings.end(Wait::Search);
        }
        let (thumbs, icons) = self.pictures_in(self.on_screen.clone());
        if thumbs.iter().all(|hash| self.thumbs.is_settled(hash))
            && icons.iter().all(|hash| self.icons.is_settled(hash))
        {
            self.timings.end(Wait::Open);
            if self.pending_status_refresh.replace(false) {
                self.last_status_refresh_ms
                    .set(Some(self.clock.now_unix_ms()));
                self.send(WorkerCommand::RefreshStatus);
            }
        }
    }

    pub(crate) fn save_timings(&self) {
        if let Some(text) = self.timings.news() {
            self.send(WorkerCommand::SaveTimings(text));
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_status_refresh(&self) -> bool {
        self.pending_status_refresh.get()
    }

    // Plumbing.

    /// Names this turn of the main thread, for the debug build's slow-turn report.
    #[cfg_attr(
        not(debug_assertions),
        expect(
            clippy::unused_self,
            clippy::missing_const_for_fn,
            reason = "debug builds only"
        )
    )]
    fn now_doing(&mut self, what: &'static str) {
        #[cfg(debug_assertions)]
        {
            self.turns.doing = what;
        }
        #[cfg(not(debug_assertions))]
        let _ = what;
    }

    fn send(&self, cmd: WorkerCommand) {
        if let Some(ref worker) = self.worker {
            worker.send(cmd);
        }
    }

    pub(crate) fn shut_down(&mut self) {
        if let Some(ref mut worker) = self.worker {
            worker.shutdown();
        }
    }

    fn start_timer(&self, timer: Timer, after_ms: u64) {
        self.send(WorkerCommand::StartTimer {
            timer,
            now_ms: self.clock.now_unix_ms(),
            after_ms,
        });
    }

    /// Docks the window at the bottom of the active display. The shelf takes the whole width and
    /// grows upwards for a preview. Stack mode floats near the focused caret when known. A notice
    /// is a short bar in the middle.
    fn place_panel(&self) {
        let Some(ref handle) = self.app_handle else {
            return;
        };
        if matches!(self.panel, Panel::Closed | Panel::Closing) {
            return;
        }
        if self.panel == Panel::NoticeBar {
            let Some(bounds) = active_bounds(NOTICE_HEIGHT) else {
                return;
            };
            let width = NOTICE_WIDTH.min(bounds.width);
            let x = bounds.x + (bounds.width - width) * 0.5;
            let next = PlacedPanel::new(
                true,
                self.view_mode,
                x,
                bounds.y,
                width,
                NOTICE_HEIGHT,
                bounds.scale_factor,
            );
            if self.last_placed.get() == Some(next) {
                return;
            }
            self.last_placed.set(Some(next));
            #[cfg(target_os = "linux")]
            shelf_platform::linux::dock(shelf_platform::ShelfBounds { x, width, ..bounds });
            handle.place(
                DisplayTarget::Primary,
                OverlayPlacement::Rect {
                    x,
                    y: bounds.y,
                    width,
                    height: NOTICE_HEIGHT,
                },
            );
            return;
        }
        if self.view_mode == ViewMode::Stack {
            let Some(work) = active_work_area() else {
                return;
            };
            let (x, y, width, height) = stack_placement_rect(work, self.last_caret_bounds);
            let next = PlacedPanel::new(
                false,
                self.view_mode,
                x,
                y,
                width,
                height,
                work.scale_factor,
            );
            if self.last_placed.get() == Some(next) {
                return;
            }
            self.last_placed.set(Some(next));
            #[cfg(target_os = "linux")]
            shelf_platform::linux::dock(shelf_platform::ShelfBounds {
                x,
                y,
                width,
                height,
                scale_factor: work.scale_factor,
            });
            handle.place(
                DisplayTarget::Primary,
                OverlayPlacement::Rect {
                    x,
                    y,
                    width,
                    height,
                },
            );
            return;
        }
        let height = if self.preview_open {
            let pane = self
                .list
                .selected_card()
                .map_or(PREVIEW_HEIGHT - SHELF_HEIGHT, |card| {
                    self.desired_preview_pane_height(card, self.last_text_scale.get())
                });
            SHELF_HEIGHT + pane
        } else {
            SHELF_HEIGHT
        };
        let Some(bounds) = active_bounds(height) else {
            return;
        };
        let next = PlacedPanel::new(
            false,
            self.view_mode,
            bounds.x,
            bounds.y,
            bounds.width,
            height,
            bounds.scale_factor,
        );
        if self.last_placed.get() == Some(next) {
            return;
        }
        self.last_placed.set(Some(next));
        #[cfg(target_os = "linux")]
        shelf_platform::linux::dock(bounds);
        handle.place(
            DisplayTarget::Primary,
            OverlayPlacement::Rect {
                x: bounds.x,
                y: bounds.y,
                width: bounds.width,
                height,
            },
        );
    }
}

/// Computes the clamped `(x, y, width, height)` rectangle for `ViewMode::Stack` inside `work`.
pub(crate) fn stack_placement_rect(
    work: shelf_platform::ShelfBounds,
    caret: Option<CaretBounds>,
) -> (f32, f32, f32, f32) {
    let work_x = if work.x.is_finite() { work.x } else { 0.0 };
    let work_y = if work.y.is_finite() { work.y } else { 0.0 };
    let work_w = if work.width.is_finite() {
        work.width.max(1.0)
    } else {
        STACK_WIDTH
    };
    let work_h = if work.height.is_finite() {
        work.height.max(1.0)
    } else {
        STACK_HEIGHT
    };
    let width = STACK_WIDTH.min(work_w);
    let height = STACK_HEIGHT.min(work_h);
    let max_x = work_x + (work_w - width).max(0.0);
    let max_y = work_y + (work_h - height).max(0.0);
    let valid_caret = caret.filter(|c| {
        c.x.is_finite()
            && c.y.is_finite()
            && c.width.is_finite()
            && c.height.is_finite()
            && c.x >= work_x
            && c.x <= work_x + work_w
            && c.y >= work_y
            && c.y <= work_y + work_h
    });
    let (x, y) = if let Some(c) = valid_caret {
        let caret_h = c.height.max(0.0);
        let x = c.x.clamp(work_x, max_x);
        let below = c.y + caret_h + CARET_GAP;
        let y = if below + height <= work_y + work_h {
            below
        } else if c.y - CARET_GAP - height >= work_y {
            c.y - CARET_GAP - height
        } else {
            below.clamp(work_y, max_y)
        };
        (x, y)
    } else {
        (work_x + (work_w - width).max(0.0) * 0.5, max_y)
    };
    (x, y, width, height)
}

/// Where a bar of `height` docks on the display in use.
pub(crate) fn active_bounds(height: f32) -> Option<shelf_platform::ShelfBounds> {
    #[cfg(target_os = "macos")]
    {
        use shelf_platform::DisplayGeometryBackend;
        Some(shelf_platform::MacDisplayGeometry.active_shelf_bounds(height))
    }
    #[cfg(target_os = "linux")]
    {
        use shelf_platform::DisplayGeometryBackend;
        let scale = rune::primary_display_scale().unwrap_or(1.0);
        Some(shelf_platform::LinuxDisplayGeometry { scale }.active_shelf_bounds(height))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = height;
        None
    }
}

/// Full visible work area of the active display in top-left logical coordinates matching Rune.
pub(crate) fn active_work_area() -> Option<shelf_platform::ShelfBounds> {
    #[cfg(target_os = "macos")]
    {
        use shelf_platform::DisplayGeometryBackend;
        Some(shelf_platform::MacDisplayGeometry.active_work_area())
    }
    #[cfg(target_os = "linux")]
    {
        use shelf_platform::DisplayGeometryBackend;
        let scale = rune::primary_display_scale().unwrap_or(1.0);
        Some(shelf_platform::LinuxDisplayGeometry { scale }.active_work_area())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

fn trace_lifecycle(msg: &str) {
    if std::env::var_os("SHELF_DEBUG_LIFECYCLE").is_some() {
        eprintln!("shelf-desktop[{}]: {msg}", SystemClock.now_unix_ms());
    }
}
