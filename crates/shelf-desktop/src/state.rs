//! What Shelf is showing and what each key, click, clip and answer does to it.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rune::{
    AppHandle, DisplayTarget, Haptic, Image, ImageCache, ImpactStrength, Key, KeyEvent,
    OverlayPlacement, PopupAnchor, PopupMenuRequest, Span, TextEdit, Tx, WakeKey, Waker,
};
use shelf_core::{AgentPolicy, Clock, LocalTime, ParsedQuery, QueryTerm, SystemClock};
use shelf_platform::{
    CaretBounds, ClipboardBackend, ClipboardRepresentation, FakePlatform, PasteOutcome,
};
use shelf_protocol::{
    ClipTrailSummary, CodeLanguage, ContentHash, ContentKind, FetchState, ItemId,
};

use shelf_store::{HistoryRetention, MemIndex, SearchCursor, SearchOptions};
use shelf_sync::PairingRequest;

use crate::aim::{Act, Aim, Pointer, SEEN_MS, Seen};
use crate::away::{Away, Whereabouts};
use crate::capture::Capture;
use crate::desktop::Desktop;
use crate::filters::{EscStep, FilterEvent, FilterState};
use crate::list::{PAGE, ResultList, Slot};
use crate::menu::{Action, CardMenu};
use crate::model::{CardItem, CodeSpans, Row, SharedSpans, merged_highlight_spans};
use crate::notice::{Notice, UNDO_WINDOW_MS, WhyNot};
use crate::pictures::Pictures;
use crate::press::Commands;
use crate::theme::{
    CARD_READING_WIDTH, CARET_GAP, CardWidth, Faint, Look, NOTICE_HEIGHT, NOTICE_WIDTH,
    PREVIEW_CHROME_HEIGHT, PREVIEW_HEIGHT, PREVIEW_LINE_HEIGHT, PREVIEW_LINK_HEIGHT,
    PREVIEW_MIN_HEIGHT, PREVIEW_WRAP_CHARS, SHELF_HEIGHT, STACK_HEIGHT, STACK_WIDTH, format_age,
};
use crate::timings::{Timings, Wait};
#[cfg(debug_assertions)]
use crate::turns::Turns;
use crate::worker::{
    Content, MAX_PREFETCH_BYTES, Peer, Purpose, Reading, Search, ShelfWorker, Timer, WorkerCommand,
    WorkerEvent,
};

/// Decoded thumbnails held at once, unless more than this are on screen.
const MAX_THUMBS: usize = 32;
/// Decoded app icons held at once, unless more than this are on screen.
const MAX_ICONS: usize = 48;
/// Bounded in-memory cache of rendered `CardItem`s for zero-hop UI-thread `MemIndex` search.
const CARD_CACHE_CAP: usize = 256;
/// Bounded LRU cache of loaded preview payloads across arrow-key steps.
const PREVIEW_CACHE_CAP: usize = 16;
/// Bounded LRU cache of merged syntax + search highlight spans.
const SPAN_CACHE_CAP: usize = 64;
/// Bounded LRU cache of per-card formatted strings (age, spoken label, micro-fact, context label).
const CARD_RENDER_CACHE_CAP: usize = 64;
/// Bounded LRU cache of `shelf_core::preview_extra_facts` results.
const EXTRA_FACTS_CACHE_CAP: usize = 16;
/// Debounce window before issuing cold preview/prefetch requests while a navigation key is held.
const HOLD_SETTLE_MS: u64 = 45;
/// Rune wake key for settling cold preview/prefetch requests after rapid key repeat.
const HOLD_SETTLE_WAKE_KEY: WakeKey = WakeKey::new(0x5348_454C_4600_0002);
/// Debounce window before sending a semantic `MeaningSearch` request to `sense.sock`.
const MEANING_DEBOUNCE_MS: u64 = 150;
/// Minimum trimmed query length (in chars) for meaning search and miss-audition tracking.
const MIN_MEANING_QUERY_CHARS: usize = 3;
/// Maximum number of semantic hits appended below exact matches.
const MEANING_RESULT_LIMIT: usize = 8;
/// Window after closing Shelf without picking within which re-copying an older clip logs a miss.
const SEARCH_MISS_WINDOW_MS: u64 = 10 * 60 * 1_000;

/// Minimum interval between automatic background status refreshes on hotkey open (30 s).
const STATUS_REFRESH_INTERVAL_MS: u64 = 30_000;
/// Cards whose pictures stay ready while hidden, so the next open is complete on its first frame.
const FIRST_SCREEN: usize = 14;
/// Clips loaded at a time on the way to the last one. Other work gets its turn in between.
pub(crate) const SLICE: usize = 1_000;
/// Cards that ⌘1 to ⌘9 paste.
const NUMBERED: usize = 9;
/// Adaptive paste-handoff polling intervals and deadline.
const PASTE_POLL_FAST_MS: u64 = 2;
const PASTE_POLL_FAST_WINDOW_MS: u64 = 30;
const PASTE_POLL_SLOW_MS: u64 = 5;
const PASTE_DEADLINE_MS: u64 = 160;
const PASTE_CHECKS_CAP: u8 = 60;
/// Multi-slot speculative paste payload LRU limits.
const PREFETCH_CACHE_CAP: usize = 8;
const PREFETCH_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Delay after hiding before idle caches, GPU budget and SQLite scratch pages are evicted.
const IDLE_EVICT_AFTER_MS: u64 = 9_000;
/// Delay after hiding before reopening resets scroll position and selection to the newest clip.
pub(crate) const REOPEN_RESET_AFTER_MS: u64 = 60_000;
/// Rune wake key for post-hide idle eviction.
const IDLE_EVICT_WAKE_KEY: WakeKey = WakeKey::new(0x5348_454C_4600_0001);
/// How long cards stay in view before anyone can be said to be looking at them.
const LOOK_MS: u64 = 400;
/// How long the keyboard may be away before another window has it for good. A system menu gives it
/// back within this, and so do `wl-copy` and `wl-paste`, which take it for a moment to be allowed
/// to use the clipboard.
const KEYBOARD_BACK_WITHIN_MS: u64 = 200;
/// How long to wait for the keyboard after asking for it, and how many times to ask again.
const KEYBOARD_COMES_WITHIN_MS: u64 = 250;
const KEYBOARD_ASKS: u8 = 6;
/// How often, and how many times, to look whether the shortcut that closes the shelf has come up.
const KEYS_HELD_MS: u64 = 20;
const KEYS_HELD_CHECKS: u8 = 50;
/// Safety cap when live key state confirms the shortcut key is still physically held (5 s).
const KEYS_HELD_MAX_CHECKS: u8 = 250;

/// A fetch that lands this soon after Return pastes by itself. After that the person has moved on.
const PASTE_ON_ARRIVAL_MS: u64 = 500;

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

/// Why the panel is being hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseReason {
    /// Explicit close by the person (Escape or toggle): restore focus to the previous app.
    User,
    /// Paste flow: `apply_paste_content` handles target activation itself.
    Paste,
    /// External dismissal (focus moved elsewhere, URL opened, or keyboard never arrived).
    External,
}

/// Where a paste has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Paste {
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

/// Adaptive polling delay for `Paste::Leaving`, clamped to remaining deadline budget.
const fn paste_poll_delay_ms(elapsed_ms: u64, remaining_ms: u64) -> u64 {
    let base = if elapsed_ms < PASTE_POLL_FAST_WINDOW_MS {
        PASTE_POLL_FAST_MS
    } else {
        PASTE_POLL_SLOW_MS
    };
    if base < remaining_ms {
        base
    } else {
        remaining_ms
    }
}

/// Approximate heap footprint of a clipboard payload for LRU byte budgeting.
fn payload_bytes(items: &[Vec<ClipboardRepresentation>]) -> usize {
    items
        .iter()
        .flatten()
        .map(|rep| rep.uti.len().saturating_add(rep.bytes.len()))
        .sum()
}

/// Bounded multi-slot LRU cache of speculative paste payloads.
#[derive(Debug, Default)]
struct PrefetchCache {
    /// Most-recently-used entries sit at the back.
    entries: VecDeque<(ItemId, Vec<Vec<ClipboardRepresentation>>, usize)>,
    total_bytes: usize,
}

impl PrefetchCache {
    fn contains(&self, id: ItemId) -> bool {
        self.entries.iter().any(|(entry_id, _, _)| *entry_id == id)
    }

    fn get_cloned(&mut self, id: ItemId) -> Option<Vec<Vec<ClipboardRepresentation>>> {
        let pos = self
            .entries
            .iter()
            .position(|(entry_id, _, _)| *entry_id == id)?;
        let entry = self.entries.remove(pos)?;
        let cloned = entry.1.clone();
        self.entries.push_back(entry);
        Some(cloned)
    }

    fn insert(&mut self, id: ItemId, items: Vec<Vec<ClipboardRepresentation>>) {
        let bytes = payload_bytes(&items);
        if bytes > PREFETCH_CACHE_MAX_BYTES {
            self.remove(id);
            return;
        }
        self.remove(id);
        while self.entries.len() >= PREFETCH_CACHE_CAP
            || self.total_bytes.saturating_add(bytes) > PREFETCH_CACHE_MAX_BYTES
        {
            let Some((_, _, evicted_bytes)) = self.entries.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted_bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.push_back((id, items, bytes));
    }

    fn remove(&mut self, id: ItemId) {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|(entry_id, _, _)| *entry_id == id)
            && let Some((_, _, bytes)) = self.entries.remove(pos)
        {
            self.total_bytes = self.total_bytes.saturating_sub(bytes);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    fn clear_and_shrink(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.total_bytes = 0;
    }
}

/// Bounded LRU-ish cache of `Rc<CardItem>` reused across synchronous UI-thread `MemIndex` searches.
#[derive(Debug, Default)]
struct CardCache {
    map: HashMap<ItemId, Rc<CardItem>>,
    order: VecDeque<ItemId>,
}

impl CardCache {
    fn get(&mut self, id: ItemId) -> Option<Rc<CardItem>> {
        let card = self.map.get(&id).cloned()?;
        if let Some(pos) = self.order.iter().position(|&k| k == id) {
            self.order.remove(pos);
            self.order.push_back(id);
        }
        Some(card)
    }

    fn insert(&mut self, card: Rc<CardItem>) {
        let id = card.id;
        if self.map.insert(id, card).is_some() {
            if let Some(pos) = self.order.iter().position(|&k| k == id) {
                self.order.remove(pos);
            }
        } else if self.map.len() > CARD_CACHE_CAP
            && let Some(oldest) = self.order.pop_front()
        {
            self.map.remove(&oldest);
        }
        self.order.push_back(id);
    }

    fn remove(&mut self, id: ItemId) {
        if self.map.remove(&id).is_some()
            && let Some(pos) = self.order.iter().position(|&k| k == id)
        {
            self.order.remove(pos);
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    fn retain_ids(&mut self, keep: &HashSet<ItemId>) {
        self.map.retain(|id, _| keep.contains(id));
        self.map.shrink_to_fit();
        self.order.retain(|id| keep.contains(id));
        self.order.shrink_to_fit();
    }

    fn clear_and_shrink(&mut self) {
        self.map.clear();
        self.map.shrink_to_fit();
        self.order.clear();
        self.order.shrink_to_fit();
    }
}

/// Cached panel geometry so unchanged bounds skip redundant `handle.place()` calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PlacedPanel {
    is_notice: bool,
    view_mode: ViewMode,
    x_bits: u32,
    y_bits: u32,
    w_bits: u32,
    h_bits: u32,
    scale_bits: u32,
}

impl PlacedPanel {
    const fn new(
        is_notice: bool,
        view_mode: ViewMode,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        scale_factor: f32,
    ) -> Self {
        Self {
            is_notice,
            view_mode,
            x_bits: x.to_bits(),
            y_bits: y.to_bits(),
            w_bits: w.to_bits(),
            h_bits: h.to_bits(),
            scale_bits: scale_factor.to_bits(),
        }
    }
}

/// Counts wrapped visual lines for preview pane sizing.
fn count_visual_lines(text: &str) -> usize {
    text.lines()
        .map(|l| l.chars().count().div_ceil(PREVIEW_WRAP_CHARS).max(1))
        .sum()
}

/// Cached full preview payload (both themes' syntax spans share one entry).
#[derive(Clone, Default)]
struct CachedPreview {
    text: Option<Rc<str>>,
    spans: Option<SharedSpans>,
    image: Option<Image>,
    trail: Option<ClipTrailSummary>,
    staleness: Option<String>,
    visual_lines: Option<usize>,
}

impl CachedPreview {
    const fn is_complete(&self) -> bool {
        self.trail.is_some() && (self.text.is_some() || self.image.is_some())
    }
}

/// Bounded 16-entry LRU cache of preview payloads keyed logically by `(ItemId, recency_ms)`.
#[derive(Default)]
struct PreviewCache {
    map: HashMap<ItemId, (u64, CachedPreview)>,
    order: VecDeque<ItemId>,
}

impl PreviewCache {
    fn touch(&mut self, id: ItemId) {
        if let Some(pos) = self.order.iter().position(|&k| k == id) {
            self.order.remove(pos);
        }
        self.order.push_back(id);
    }

    fn get_cloned(&mut self, id: ItemId, recency_ms: u64) -> Option<CachedPreview> {
        let entry = self
            .map
            .get(&id)
            .filter(|(r, _)| *r == recency_ms)
            .map(|(_, v)| v.clone())?;
        self.touch(id);
        Some(entry)
    }

    fn is_complete(&self, id: ItemId, recency_ms: u64) -> bool {
        self.map
            .get(&id)
            .is_some_and(|(r, v)| *r == recency_ms && v.is_complete())
    }

    fn upsert(&mut self, id: ItemId, recency_ms: u64) -> &mut CachedPreview {
        let exists = self.map.contains_key(&id);
        if !exists
            && self.map.len() >= PREVIEW_CACHE_CAP
            && let Some(oldest) = self.order.pop_front()
        {
            self.map.remove(&oldest);
        }
        self.touch(id);
        let entry = self
            .map
            .entry(id)
            .or_insert_with(|| (recency_ms, CachedPreview::default()));
        if entry.0 != recency_ms {
            *entry = (recency_ms, CachedPreview::default());
        }
        &mut entry.1
    }

    fn remove_id(&mut self, id: ItemId) {
        if self.map.remove(&id).is_some()
            && let Some(pos) = self.order.iter().position(|&k| k == id)
        {
            self.order.remove(pos);
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    fn clear_and_shrink(&mut self) {
        self.map.clear();
        self.map.shrink_to_fit();
        self.order.clear();
        self.order.shrink_to_fit();
    }
}

/// Which text surface a cached merged-span slice belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SpanSlot {
    Card,
    PreviewExcerpt,
    PreviewFull,
    StackExpanded,
}

/// Identifies which clip and text surface a cached merged-span slice belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct SpanTarget {
    pub(crate) id: ItemId,
    pub(crate) recency_ms: u64,
    pub(crate) slot: SpanSlot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct SpanKey {
    target: SpanTarget,
    dark: bool,
    terms_rev: u64,
}

/// Bounded 64-entry LRU cache of merged syntax + search highlight spans.
#[derive(Debug, Default)]
struct SpanCache {
    map: HashMap<SpanKey, Option<Rc<[Span]>>>,
    order: VecDeque<SpanKey>,
}

impl SpanCache {
    fn get(&mut self, key: SpanKey) -> Option<Option<Rc<[Span]>>> {
        let entry = self.map.get(&key).cloned()?;
        if let Some(pos) = self.order.iter().position(|&k| k == key) {
            self.order.remove(pos);
            self.order.push_back(key);
        }
        Some(entry)
    }

    fn insert(&mut self, key: SpanKey, value: Option<Rc<[Span]>>) {
        if self.map.insert(key, value).is_some() {
            if let Some(pos) = self.order.iter().position(|&k| k == key) {
                self.order.remove(pos);
            }
        } else if self.map.len() > SPAN_CACHE_CAP
            && let Some(oldest) = self.order.pop_front()
        {
            self.map.remove(&oldest);
        }
        self.order.push_back(key);
    }

    fn remove_id(&mut self, id: ItemId) {
        self.map.retain(|k, _| k.target.id != id);
        self.order.retain(|k| k.target.id != id);
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    fn clear_and_shrink(&mut self) {
        self.map.clear();
        self.map.shrink_to_fit();
        self.order.clear();
        self.order.shrink_to_fit();
    }
}

/// Shared formatted strings reused across frames for a visible card or stack row.
#[derive(Debug, Clone)]
pub(crate) struct CardStrings {
    pub(crate) age: Rc<str>,
    pub(crate) spoken: Rc<str>,
    pub(crate) micro_fact: Option<Rc<str>>,
    pub(crate) context_label: Option<Rc<str>>,
}

#[derive(Debug)]
struct CachedCardStrings {
    recency_ms: u64,
    now_ms: u64,
    away: Option<String>,
    strings: CardStrings,
}

/// Bounded 64-entry LRU cache of per-card formatted strings.
#[derive(Debug, Default)]
struct CardRenderCache {
    map: HashMap<ItemId, CachedCardStrings>,
    order: VecDeque<ItemId>,
}

impl CardRenderCache {
    fn touch(&mut self, id: ItemId) {
        if let Some(pos) = self.order.iter().position(|&k| k == id) {
            self.order.remove(pos);
        }
        self.order.push_back(id);
    }

    fn get(
        &mut self,
        id: ItemId,
        recency_ms: u64,
        now_ms: u64,
        away: Option<&str>,
    ) -> Option<CardStrings> {
        let strings = self
            .map
            .get(&id)
            .filter(|e| {
                e.recency_ms == recency_ms && e.now_ms == now_ms && e.away.as_deref() == away
            })
            .map(|e| e.strings.clone())?;
        self.touch(id);
        Some(strings)
    }

    fn insert(
        &mut self,
        id: ItemId,
        recency_ms: u64,
        now_ms: u64,
        away: Option<&str>,
        strings: CardStrings,
    ) {
        let entry = CachedCardStrings {
            recency_ms,
            now_ms,
            away: away.map(ToOwned::to_owned),
            strings,
        };
        if self.map.insert(id, entry).is_none()
            && self.map.len() > CARD_RENDER_CACHE_CAP
            && let Some(oldest) = self.order.pop_front()
        {
            self.map.remove(&oldest);
        }
        self.touch(id);
    }

    fn remove_id(&mut self, id: ItemId) {
        if self.map.remove(&id).is_some()
            && let Some(pos) = self.order.iter().position(|&k| k == id)
        {
            self.order.remove(pos);
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    fn clear_and_shrink(&mut self) {
        self.map.clear();
        self.map.shrink_to_fit();
        self.order.clear();
        self.order.shrink_to_fit();
    }
}

#[derive(Debug)]
struct CachedExtraFacts {
    recency_ms: u64,
    now_ms: u64,
    has_full: bool,
    facts: Rc<[String]>,
}

/// Bounded 16-entry LRU cache of `shelf_core::preview_extra_facts` output.
#[derive(Debug, Default)]
struct ExtraFactsCache {
    map: HashMap<ItemId, CachedExtraFacts>,
    order: VecDeque<ItemId>,
}

impl ExtraFactsCache {
    fn touch(&mut self, id: ItemId) {
        if let Some(pos) = self.order.iter().position(|&k| k == id) {
            self.order.remove(pos);
        }
        self.order.push_back(id);
    }

    fn get(
        &mut self,
        id: ItemId,
        recency_ms: u64,
        now_ms: u64,
        has_full: bool,
    ) -> Option<Rc<[String]>> {
        let facts = self
            .map
            .get(&id)
            .filter(|e| e.recency_ms == recency_ms && e.now_ms == now_ms && e.has_full == has_full)
            .map(|e| Rc::clone(&e.facts))?;
        self.touch(id);
        Some(facts)
    }

    fn insert(
        &mut self,
        id: ItemId,
        recency_ms: u64,
        now_ms: u64,
        has_full: bool,
        facts: Rc<[String]>,
    ) {
        let entry = CachedExtraFacts {
            recency_ms,
            now_ms,
            has_full,
            facts,
        };
        if self.map.insert(id, entry).is_none()
            && self.map.len() > EXTRA_FACTS_CACHE_CAP
            && let Some(oldest) = self.order.pop_front()
        {
            self.map.remove(&oldest);
        }
        self.touch(id);
    }

    fn remove_id(&mut self, id: ItemId) {
        if self.map.remove(&id).is_some()
            && let Some(pos) = self.order.iter().position(|&k| k == id)
        {
            self.order.remove(pos);
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    fn clear_and_shrink(&mut self) {
        self.map.clear();
        self.map.shrink_to_fit();
        self.order.clear();
        self.order.shrink_to_fit();
    }
}

/// The clipboard as it was when a copy was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardMark {
    /// What the system counts. It counts every copy at once.
    Counted(i64),
    /// How many copies Shelf heard of, where the system does not count. News of Shelf's own comes
    /// late, and is then taken for somebody else's.
    Heard(u64),
}

/// A copy waiting for its content.
#[derive(Debug, Clone, Copy)]
struct Copying {
    id: ItemId,
    plain_only: bool,
    /// Copying anything else in the meantime calls it off.
    mark: ClipboardMark,
    /// Panel open generation when the copy was requested so a late copy never closes a reopened shelf.
    open_gen: u64,
}

/// A clip that can still be brought back.
#[derive(Debug)]
struct Deleted {
    id: ItemId,
    /// Its place on the strip, unless it was no longer there.
    slot: Option<Slot>,
    until_ms: u64,
}

/// Which readings of the store are under way.
#[derive(Debug, Default)]
struct Readings {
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
const fn has_failed(state: &FetchState) -> bool {
    matches!(
        state,
        FetchState::Gone | FetchState::Changed | FetchState::Failed { .. }
    )
}

/// Debounced semantic query waiting for `Timer::MeaningSearch` and settled exact results.
#[derive(Debug, Clone)]
struct PendingMeaningQuery {
    generation: u64,
    query: String,
    filter: Box<ParsedQuery>,
    timer_fired: bool,
}

fn embedding_query_text(parsed: &ParsedQuery) -> String {
    let mut parts = Vec::with_capacity(parsed.terms.len());
    for term in &parsed.terms {
        match term {
            QueryTerm::Token(s) | QueryTerm::Phrase(s) => {
                let t = s.trim();
                if !t.is_empty() {
                    parts.push(t);
                }
            }
        }
    }
    parts.join(" ")
}

fn looks_like_secret_query(query: &str) -> bool {
    if query.len() > 64 && !query.contains(' ') {
        return true;
    }
    const PREFIXES: &[&str] = &[
        "ghp_",
        "github_pat_",
        "sk-",
        "AKIA",
        "eyJ",
        "xoxb-",
        "xoxp-",
        "AIza",
        "Bearer ",
    ];
    PREFIXES.iter().any(|prefix| query.starts_with(prefix))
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
    pub(crate) agent_policy: AgentPolicy,
    pub(crate) agent_reads_1h: u64,
    pub(crate) active_waiters: Vec<shelf_cli::ipc::ActiveWaiter>,
    pub(crate) accessibility_granted: bool,
    pub(crate) login_item_enabled: bool,
    pub(crate) peers: Vec<Peer>,
    pub(crate) sync_active: bool,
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
            agent_policy: AgentPolicy::default(),
            agent_reads_1h: 0,
            active_waiters: Vec::new(),
            accessibility_granted: true,
            login_item_enabled: false,
            peers: Vec::new(),
            sync_active: false,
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

    /// Takes in everything the worker has answered since the last turn.
    pub(crate) fn poll(&mut self, _t: f64, tx: &mut Tx) -> bool {
        self.now_doing("taking in answers");
        if self.is_open() {
            self.search_if_edited(tx);
        }
        let mut changed = false;
        if let Some(events) = self.worker.as_ref().map(ShelfWorker::drain_events) {
            for ev in events {
                changed |= self.on_event(ev, tx);
            }
        }
        if self.readings.seeking_end && self.mem_index.is_some() {
            self.advance_mem_seek_end(tx);
            changed = true;
        }
        if self.is_open()
            && self
                .hold_settle_at_ms
                .is_some_and(|at| self.clock.now_unix_ms() >= at)
        {
            changed |= self.flush_hold_settle();
        }
        if !self.is_open()
            && self
                .idle_evict_at_ms
                .is_some_and(|at| self.clock.now_unix_ms() >= at)
        {
            self.evict_idle_caches();
            changed = true;
        }
        changed
    }

    pub(crate) fn on_event(&mut self, ev: WorkerEvent, tx: &mut Tx) -> bool {
        match ev {
            WorkerEvent::IndexReady(idx) => {
                self.mem_index = Some(idx);
                if self.shown.is_none() || self.dirty_while_hidden {
                    self.start_search();
                    return true;
                }
                false
            }
            WorkerEvent::UtcOffset(offset) => {
                self.local_utc_offset_secs = offset;
                false
            }
            WorkerEvent::Results {
                generation,
                reading,
                rows,
                next,
                total,
            } => {
                if generation != self.readings.generation {
                    return false;
                }
                if let Some(total) = total {
                    self.total_active = total;
                }
                self.on_results(reading, rows, next, tx);
                true
            }
            WorkerEvent::Cards { cards, gone } => {
                let shared: Vec<Rc<CardItem>> = cards.into_iter().map(Rc::new).collect();
                {
                    let mut render_cache = self.card_render_cache.borrow_mut();
                    for card in &shared {
                        render_cache.remove_id(card.id);
                        self.card_cache.insert(Rc::clone(card));
                    }
                }
                for id in &gone {
                    self.invalidate_item_caches(*id);
                }
                self.list.adopt_shared_cards(shared);
                self.list.drop_gone(&gone);
                self.load_pictures();
                self.maybe_prefetch_selected();
                self.do_what_waited(tx);
                true
            }
            WorkerEvent::PrefetchedContent { id, items } => {
                self.prefetch_in_flight.remove(&id);
                if self.is_open() {
                    self.prefetched.insert(id, items);
                }
                false
            }
            WorkerEvent::PreviewContextLoaded {
                id,
                trail,
                staleness,
            } => {
                if !self.preview_open {
                    return false;
                }
                let Some(at) = self.list.position(id) else {
                    return false;
                };
                let recency_ms = self.list.slots()[at].recency_ms;
                let selected = self.list.selected() == Some(id);
                let entry = self.preview_cache.upsert(id, recency_ms);
                if selected {
                    entry.trail = Some(trail.clone());
                    entry.staleness.clone_from(&staleness);
                    self.preview_trail = Some(trail);
                    self.preview_staleness = staleness;
                    true
                } else {
                    entry.trail = Some(trail);
                    entry.staleness = staleness;
                    false
                }
            }
            WorkerEvent::Pictures { thumbs, icons } => {
                if let Some(ref cache) = self.image_cache {
                    for (hash, bytes) in thumbs {
                        let picture = bytes.map(|bytes| (bytes, Faint::default()));
                        self.thumbs.admit(cache, hash, picture);
                    }
                    for (hash, icon) in icons {
                        self.icons.admit(cache, hash, icon);
                    }
                }
                self.is_open()
            }
            WorkerEvent::SiteIcon { site, icon } => {
                self.list.set_site_icon(&site, icon);
                self.icons.clear_absent();
                self.load_pictures();
                self.is_open()
            }
            WorkerEvent::Page { address } => {
                // Whatever was after the site and path may be secret, so no log gets it.
                if self.is_open() && tx.open_url_redacted(&address).is_ok() {
                    self.hide_panel(tx, CloseReason::External);
                }
                true
            }
            WorkerEvent::StoreMutated => {
                self.clear_derived_caches();
                self.thumbs.clear_absent();
                self.icons.clear_absent();
                let had_meaning = !self.meaning_hits.is_empty();
                self.reset_meaning_results();
                if !self.is_open() {
                    if self.mem_index.is_some() {
                        self.start_search();
                        return false;
                    }
                    self.dirty_while_hidden = true;
                    return false;
                }
                self.order_changed = true;
                self.refresh();
                let parsed = self.parse_local_search(&self.current_search());
                self.schedule_meaning_search(&parsed);
                had_meaning
            }
            WorkerEvent::ClipCaptured { id, created_at_ms } => {
                self.check_search_miss_on_capture(id, created_at_ms);
                false
            }
            WorkerEvent::MeaningResults { generation, cards } => {
                self.on_meaning_results(generation, cards)
            }
            WorkerEvent::NotKept(why) => {
                self.tell(Notice::NotKept(why), tx);
                true
            }
            WorkerEvent::NotSaved(why) => {
                self.tell(Notice::NotSaved(why), tx);
                self.refresh();
                true
            }
            WorkerEvent::Gone(id) => {
                self.invalidate_item_caches(id);
                self.list.drop_gone(&[id]);
                self.tell(Notice::Gone, tx);
                true
            }
            WorkerEvent::CannotRead(why) => {
                if self.is_open() {
                    self.say(Notice::CannotRead(why));
                }
                true
            }
            WorkerEvent::ToggleRequested {
                activation_token,
                pressed_at_ms,
            } => self.on_command(activation_token, pressed_at_ms, tx),
            #[cfg(target_os = "linux")]
            WorkerEvent::KeyRepeat(repeat_ms) => {
                self.commands.repeat_ms = repeat_ms;
                false
            }
            WorkerEvent::Content {
                id,
                plain_only,
                purpose,
                content,
            } => {
                match purpose {
                    Purpose::Paste => self.on_paste_content(id, plain_only, content, tx),
                    Purpose::Copy => self.on_copy_content(id, plain_only, content, tx),
                }
                true
            }
            WorkerEvent::Due(Timer::Keyboard(number)) => {
                if number == self.keyboard_waits {
                    self.on_no_keyboard(tx);
                }
                true
            }
            WorkerEvent::Due(Timer::LookedAt(view)) => {
                if self.is_open() && view == self.views {
                    self.want_site_icons();
                }
                false
            }
            WorkerEvent::Due(Timer::KeysHeld) => self.close_once_let_go(tx),
            WorkerEvent::Due(Timer::MeaningSearch(generation)) => {
                if !self.is_open() || generation != self.meaning_gen {
                    return false;
                }
                if self.readings.awaiting {
                    if let Some(pending) = self.pending_meaning_query.as_mut()
                        && pending.generation == generation
                    {
                        pending.timer_fired = true;
                    }
                    return false;
                }
                if let Some(pending) = self
                    .pending_meaning_query
                    .take_if(|p| p.generation == generation)
                {
                    self.dispatch_meaning_search(pending);
                }
                false
            }
            WorkerEvent::Due(Timer::PasteCheck) => {
                self.finish_paste(true, tx);
                true
            }
            WorkerEvent::Due(Timer::NoticeDone(number)) => {
                if number != self.notice_number {
                    return false;
                }
                self.dismiss_notice(tx);
                true
            }
            WorkerEvent::FullTextPreviewLoaded { id, text, code } => {
                if !self.preview_open {
                    return false;
                }
                let Some(at) = self.list.position(id) else {
                    return false;
                };
                let recency_ms = self.list.slots()[at].recency_ms;
                let rc_text: Rc<str> = Rc::from(text);
                let spans = code.as_ref().map(CodeSpans::share);
                let visual_lines = count_visual_lines(&rc_text);
                let selected = self.list.selected() == Some(id);
                let entry = self.preview_cache.upsert(id, recency_ms);
                entry.visual_lines = Some(visual_lines);
                if selected {
                    entry.text = Some(Rc::clone(&rc_text));
                    entry.spans.clone_from(&spans);
                    self.preview_spans = spans;
                    self.preview_full_text = Some(rc_text);
                    self.preview_visual_lines = Some(visual_lines);
                    true
                } else {
                    entry.text = Some(rc_text);
                    entry.spans = spans;
                    false
                }
            }
            WorkerEvent::FullImagePreviewLoaded { id, bytes } => {
                if !self.preview_open {
                    return false;
                }
                let Some(at) = self.list.position(id) else {
                    return false;
                };
                let recency_ms = self.list.slots()[at].recency_ms;
                let image = self.image_cache.as_ref().map(|c| c.load(bytes));
                let selected = self.list.selected() == Some(id);
                let entry = self.preview_cache.upsert(id, recency_ms);
                if selected {
                    if let Some(ref img) = image {
                        entry.image = Some(img.clone());
                    }
                    self.preview_image = image;
                    true
                } else {
                    if image.is_some() {
                        entry.image = image;
                    }
                    false
                }
            }
            WorkerEvent::StatusUpdated {
                agent_policy,
                accessibility_granted,
                login_item_enabled,
                peers,
                sync_active,
                show_site_icons,
                view_mode,
                view_mode_gen,
                history_retention,
                history_retention_gen,
                sense_ocr_enabled,
                sense_ocr_gen,
                sense_meaning_search,
                sense_meaning_gen,
                vectors_indexed,
                pairing,
                agent_reads_1h,
                active_waiters,
            } => {
                self.agent_policy = agent_policy;
                self.accessibility_granted = accessibility_granted;
                self.login_item_enabled = login_item_enabled;
                self.peers = peers;
                self.sync_active = sync_active;
                self.show_site_icons = show_site_icons;
                self.pairing = pairing;
                self.agent_reads_1h = agent_reads_1h;
                self.active_waiters = active_waiters;
                self.vectors_indexed = vectors_indexed;
                if view_mode_gen == self.view_mode_gen && self.view_mode != view_mode {
                    self.apply_view_mode(view_mode, Some(tx));
                }
                if history_retention_gen == self.retention_gen {
                    self.history_retention = history_retention;
                }
                if sense_ocr_gen == self.sense_ocr_gen {
                    self.sense_ocr_enabled = sense_ocr_enabled;
                }
                if sense_meaning_gen == self.sense_meaning_gen {
                    self.sense_meaning_search = sense_meaning_search;
                    if !sense_meaning_search {
                        self.reset_meaning_results();
                    }
                }
                true
            }
            WorkerEvent::RetentionPreview {
                retention,
                expired_count,
                generation,
            } => {
                if !self.settings_open || generation != self.retention_preview_gen {
                    return false;
                }
                if expired_count == 0 {
                    self.pending_retention_confirm = None;
                    self.history_retention = retention;
                    self.retention_gen = self.retention_gen.wrapping_add(1);
                    self.send(WorkerCommand::ApplyRetention {
                        retention,
                        generation: self.retention_gen,
                        confirmed: false,
                        preview_gen: generation,
                    });
                } else {
                    self.pending_retention_confirm = Some((retention, expired_count));
                }
                true
            }
            WorkerEvent::WaitersUpdated(waiters) => {
                self.now_ms = self.clock.now_unix_ms();
                self.active_waiters = waiters;
                true
            }
            WorkerEvent::FetchUpdate { id, state } => {
                self.on_fetch(id, state, tx);
                true
            }

            WorkerEvent::FatalError(message) => {
                self.say(Notice::Fatal(message));
                true
            }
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

    // Finding clips.

    fn on_results(
        &mut self,
        reading: Reading,
        rows: Vec<crate::model::Row>,
        next: Option<SearchCursor>,
        tx: &mut Tx,
    ) {
        self.now_ms = self.clock.now_unix_ms();
        let was_empty = self.list.is_empty();
        let ringed = self.list.selected();
        match reading {
            Reading::New => {
                let was_awaiting = self.readings.awaiting;
                let prev_exact_len = self.list.exact_len();
                let prev_exact_ids: Vec<ItemId> = self.list.slots()[..prev_exact_len]
                    .iter()
                    .map(|s| s.id)
                    .collect();
                for row in &rows {
                    if let Some(card) = &row.card {
                        self.card_cache.insert(Rc::new((**card).clone()));
                    }
                }
                self.list.replace(rows, next);
                let exact_changed = self.list.slots().len() != prev_exact_ids.len()
                    || self
                        .list
                        .slots()
                        .iter()
                        .zip(&prev_exact_ids)
                        .any(|(s, id)| s.id != *id);
                if !was_awaiting && exact_changed {
                    self.reset_meaning_results();
                } else {
                    self.meaning_hits.clear();
                }
                self.readings.awaiting = false;
                if self.shown != self.readings.searched {
                    self.shown.clone_from(&self.readings.searched);
                    self.show_numbers(self.numbers_shown());
                }
                // A clip the person chose and that is gone leaves nothing selected. They did not
                // choose the one that took its place.
                if !self.chose {
                    self.list.select_first();
                    self.on_screen = 0..self.on_screen.len();
                    tx.scroll_to_instant("strip", 0.0, 0.0);
                }
                if self.list.selected() != ringed {
                    self.reset_preview_payload();
                }
                if let Some(id) = self.list.selected().filter(|_| self.preview_open) {
                    let complete = self.restore_preview_from_cache(id);
                    if !complete {
                        self.send(WorkerCommand::LoadFullPreview { id });
                    }
                }
                if let Some(pending) = self
                    .pending_meaning_query
                    .take_if(|p| p.timer_fired && p.generation == self.meaning_gen)
                    && self.is_open()
                {
                    self.dispatch_meaning_search(pending);
                }
            }
            Reading::Again => {
                self.readings.refreshing = false;
                let count = rows.len();
                if !self.list.refresh(rows, next) {
                    self.read_again(count * 8);
                    return;
                }
                if was_empty {
                    self.list.select_first();
                }
            }
            Reading::More => {
                self.readings.loading_more = false;
                self.list.append(rows, next);
            }
        }
        if self.readings.stale {
            self.readings.stale = false;
            self.refresh();
        }
        if self.readings.seeking_end {
            self.seek_end(tx);
        }
        self.settle_window();
        self.maybe_prefetch_selected();
        self.do_what_waited(tx);
        self.load_what_waits();
    }

    /// Loads what the visible part of the strip needs and lets go of what it does not.
    fn settle_window(&mut self) {
        let window = self.list.window(&self.on_screen);
        let ids = self.list.trim_to(&window);
        if !ids.is_empty() {
            self.send(WorkerCommand::LoadCards { ids });
        }
        self.load_pictures();
        self.look_again();
        if self.on_screen.end + PAGE / 2 >= self.list.len() {
            self.load_more(PAGE);
        }
    }

    /// Something else is on screen, so wait and see whether it stays there.
    fn look_again(&mut self) {
        self.views += 1;
        if self.is_open() && self.show_site_icons {
            self.start_timer(Timer::LookedAt(self.views), LOOK_MS);
        }
    }

    fn want_site_icons(&self) {
        let end = self.on_screen.end.min(self.list.len());
        let start = self.on_screen.start.min(end);
        let ids: Vec<ItemId> = self.list.slots()[start..end]
            .iter()
            .filter_map(|slot| slot.card.as_ref())
            .filter(|card| card.page.as_ref().is_some_and(|page| page.icon.is_none()))
            .map(|card| card.id)
            .collect();
        if !ids.is_empty() {
            self.send(WorkerCommand::WantSiteIcons { ids });
        }
    }

    fn load_pictures(&mut self) {
        let near = self.on_screen.start.saturating_sub(2)..self.on_screen.end.saturating_add(4);
        let (thumbs, icons) = self.pictures_in(near);
        let thumbs = self.thumbs.want(thumbs);
        let icons = self.icons.want(icons);
        if !(thumbs.is_empty() && icons.is_empty()) {
            self.send(WorkerCommand::LoadPictures { thumbs, icons });
        }
    }

    fn pictures_in(&self, places: Range<usize>) -> (HashSet<ContentHash>, HashSet<ContentHash>) {
        let cards = || {
            let end = places.end.min(self.list.len());
            let start = places.start.min(end);
            self.list.slots()[start..end]
                .iter()
                .filter_map(|slot| slot.card.as_ref())
        };
        (
            cards().filter_map(|c| c.thumb_hash).collect(),
            cards()
                .flat_map(|c| [c.icon_hash, c.page.as_ref().and_then(|p| p.icon)])
                .flatten()
                .collect(),
        )
    }

    /// The strip reports which cards overlap its viewport.
    pub(crate) fn on_visible(&mut self, range: Range<usize>) {
        if self.on_screen != range {
            self.on_screen = range;
            self.settle_window();
        }
    }

    fn load_more(&mut self, how_many: usize) {
        if let Some(offset) = self.mem_next_offset
            && let Some(idx) = self.mem_index.clone()
            && let Some(search) = self.readings.searched.clone()
        {
            if self.readings.loading_more || self.readings.refreshing || self.readings.awaiting {
                return;
            }
            let guard = match idx.try_read() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return,
            };
            let parsed = self.parse_local_search(&search);
            let res = guard.search_with_options(
                &parsed,
                None,
                how_many,
                offset,
                SearchOptions {
                    include_facets: false,
                    include_day_histogram: false,
                },
            );
            drop(guard);
            let (rows, cached, missing) =
                self.build_mem_rows(&res.ids, &res.recencies_ms, how_many == PAGE);
            self.list.append(rows, None);
            if !cached.is_empty() {
                self.list.adopt_shared_cards(cached);
            }
            let next_off = offset + res.ids.len();
            self.mem_next_offset =
                (!res.ids.is_empty() && next_off < res.total_matches).then_some(next_off);
            if !missing.is_empty() {
                self.send(WorkerCommand::LoadCards { ids: missing });
            }
            return;
        }
        let r = &mut self.readings;
        let from = self.list.next_page();
        if from.is_none() || r.loading_more || r.refreshing || r.awaiting {
            return;
        }
        let Some(search) = r.searched.clone() else {
            return;
        };
        r.loading_more = true;
        let generation = r.generation;
        let detail = if how_many == PAGE { 0..PAGE } else { 0..0 };
        self.send(WorkerCommand::Query {
            generation,
            search,
            reading: Reading::More,
            from,
            count: how_many,
            detail,
        });
    }

    fn current_search(&self) -> Search {
        Search(self.filters.clone())
    }

    fn parse_local_search(&self, search: &Search) -> shelf_core::ParsedQuery {
        let offset = |_unix_s: i64| self.local_utc_offset_secs;
        let local = LocalTime {
            now_ms: self.clock.now_unix_ms(),
            utc_offset_at: &offset,
        };
        search.0.compile(&local)
    }

    pub(crate) fn build_mem_rows(
        &mut self,
        ids: &[ItemId],
        recencies_ms: &[u64],
        load_cards: bool,
    ) -> (Vec<Row>, Vec<Rc<CardItem>>, Vec<ItemId>) {
        let default_width = CardWidth {
            points: CARD_READING_WIDTH,
            grows: true,
        };
        let mut rows = Vec::with_capacity(ids.len());
        let mut cached = Vec::new();
        let mut missing = Vec::new();
        for (idx, &id) in ids.iter().enumerate() {
            let recency_ms = recencies_ms
                .get(idx)
                .copied()
                .unwrap_or_else(|| id.checked_timestamp_ms().unwrap_or(0));
            if let Some(card) = self
                .card_cache
                .get(id)
                .filter(|card| card.recency_ms == recency_ms)
            {
                rows.push(Row {
                    id,
                    recency_ms,
                    width: card.width,
                    card: None,
                });
                cached.push(card);
            } else {
                rows.push(Row {
                    id,
                    recency_ms,
                    width: default_width,
                    card: None,
                });
                if load_cards {
                    missing.push(id);
                }
            }
        }
        (rows, cached, missing)
    }

    /// Starts a search from the top. What waited for an earlier one is dropped.
    pub(crate) fn start_search(&mut self) {
        self.chose = false;
        self.drop_waiting(|_| true);
        self.search();
    }

    fn search(&mut self) {
        let search = self.current_search();
        let parsed = self.parse_local_search(&search);
        self.reset_meaning_results();
        self.schedule_meaning_search(&parsed);
        // A context menu opened in this same turn anchors to its card's key at the end of the
        // frame, so let the worker answer on the next tick instead of removing the anchor now.
        if self.menu.is_none()
            && let Some(idx) = self.mem_index.clone()
        {
            let guard = match idx.try_read() {
                Ok(guard) => Some(guard),
                Err(std::sync::TryLockError::Poisoned(err)) => Some(err.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => None,
            };
            if let Some(guard) = guard {
                self.has_other_device_clips = guard.has_other_device_clips();
                let res = guard.search_with_options(
                    &parsed,
                    None,
                    PAGE,
                    0,
                    SearchOptions {
                        include_facets: true,
                        include_day_histogram: false,
                    },
                );
                drop(guard);
                self.match_count = Some(res.total_matches);
                self.match_oldest_ms = res.oldest_ms;
                self.match_newest_ms = res.newest_ms;
                self.saved_count = res.saved_count;
                self.top_apps = res.top_apps;
                self.top_sites = res.top_sites;
                self.top_langs = res.top_langs;
                self.top_devices = res.top_devices;
                let next_terms = parsed.highlight_terms();
                if next_terms != self.highlight_terms {
                    self.highlight_terms = next_terms;
                    self.terms_rev = self.terms_rev.wrapping_add(1);
                }
                if search.0.text.is_empty() && !search.0.is_narrowed() {
                    self.total_active = u64::try_from(res.total_matches).unwrap_or(u64::MAX);
                }
                let (rows, cached, _missing) =
                    self.build_mem_rows(&res.ids, &res.recencies_ms, false);
                let ringed = self.list.selected();
                self.now_ms = self.clock.now_unix_ms();
                self.list.replace(rows, None);
                if !cached.is_empty() {
                    self.list.adopt_shared_cards(cached);
                }
                self.mem_next_offset = (res.total_matches > res.ids.len()).then_some(res.ids.len());
                self.readings = Readings {
                    generation: self.readings.generation + 1,
                    awaiting: false,
                    searched: Some(search.clone()),
                    ..Readings::default()
                };
                self.shown = Some(search);
                self.dirty_while_hidden = false;
                self.show_numbers(self.numbers_shown());
                if !self.chose {
                    self.list.select_first();
                    self.on_screen = 0..self.on_screen.len();
                }
                if self.list.selected() != ringed {
                    self.reset_preview_payload();
                }
                if let Some(id) = self.list.selected().filter(|_| self.preview_open) {
                    let complete = self.restore_preview_from_cache(id);
                    if !complete {
                        self.send(WorkerCommand::LoadFullPreview { id });
                    }
                }
                // `settle_window()` loads only the visible window cards missing from `self.list`
                // after `list.replace` preserved surviving cards, avoiding duplicate `LoadCards`.
                self.settle_window();
                self.maybe_prefetch_selected();
                self.load_what_waits();
                return;
            }
        }
        self.mem_next_offset = None;
        self.readings = Readings {
            generation: self.readings.generation + 1,
            awaiting: self.worker.is_some(),
            searched: Some(search.clone()),
            ..Readings::default()
        };
        self.dirty_while_hidden = false;
        self.send(WorkerCommand::Query {
            generation: self.readings.generation,
            search,
            reading: Reading::New,
            from: None,
            count: PAGE,
            detail: 0..PAGE,
        });
    }

    /// Reads the same search again after a change. While hidden there is nothing to hold still, so
    /// the list simply starts over and snaps scroll back to the newest clip on next open.
    fn refresh(&mut self) {
        if !self.is_open() {
            self.scroll_reset_pending = true;
            if self.mem_index.is_some() {
                self.start_search();
            } else {
                self.dirty_while_hidden = true;
            }
            return;
        }
        if self.readings.awaiting || self.readings.refreshing || self.readings.loading_more {
            self.readings.stale = true;
            return;
        }
        self.read_again(PAGE);
    }

    fn change(&mut self, cmd: WorkerCommand) {
        self.order_changed = true;
        self.send(cmd);
        self.read_afresh();
    }

    /// Reads what is on screen again and ignores answers to readings taken before now, so a clip
    /// just deleted, restored, starred or fetched never flickers back.
    fn read_afresh(&mut self) {
        if self.readings.awaiting {
            let seeking_end = self.readings.seeking_end;
            self.search();
            self.readings.seeking_end = seeking_end;
        } else {
            self.readings.generation += 1;
            self.readings.stale = false;
            self.readings.loading_more = false;
            self.read_again(PAGE);
        }
    }

    /// Reads the newest `count` clips again, where new ones arrive, and the ones around the screen,
    /// however far down that is. The rest waits until it is scrolled to or searched for.
    fn read_again(&mut self, count: usize) {
        let Some(search) = self.readings.searched.clone() else {
            return;
        };
        self.readings.refreshing = true;
        self.send(WorkerCommand::Query {
            generation: self.readings.generation,
            search,
            reading: Reading::Again,
            from: None,
            count,
            detail: 0..count.min(PAGE),
        });
        let window = self.list.window(&self.on_screen);
        let further_down: Vec<ItemId> = self.list.slots()
            [window.start.max(PAGE).min(window.end)..window.end]
            .iter()
            .map(|s| s.id)
            .collect();
        if !further_down.is_empty() {
            self.send(WorkerCommand::LoadCards { ids: further_down });
        }
    }

    /// Searches again if the text or filter state differs from the last search.
    pub(crate) fn search_if_edited(&mut self, tx: &mut Tx) {
        if self.search_edit.text != self.filters.text {
            self.filters
                .apply(FilterEvent::SyncText(self.search_edit.text.clone()));
        }
        let edited = self
            .readings
            .searched
            .as_ref()
            .is_some_and(|s| s.0 != self.filters);
        if edited || self.readings.searched.is_none() && !self.filters.text.is_empty() {
            self.cancel_hold_settle(tx);
            self.reset_preview_payload();
            tx.scroll_to_instant("strip", 0.0, 0.0);
            self.timings.start(Wait::Search);
            self.start_search();
        }
    }

    /// Applies a structured [`FilterEvent`], keeps `search_edit` synced, and re-runs search when
    /// the filter state changes.
    pub(crate) fn dispatch_filter(&mut self, event: FilterEvent, tx: &mut Tx) -> EscStep {
        let is_sync = matches!(event, FilterEvent::SyncText(_));
        let scrolls_kind = matches!(
            event,
            FilterEvent::SetKind(_) | FilterEvent::StepKind { .. }
        );
        if !is_sync && self.search_edit.text != self.filters.text {
            self.filters
                .apply(FilterEvent::SyncText(self.search_edit.text.clone()));
        }
        let transition = self.filters.apply(event);
        if self.search_edit.text != self.filters.text {
            self.search_edit = TextEdit::new(&self.filters.text);
        }
        if scrolls_kind {
            tx.scroll_into_view_in("filter-scroll", self.filters.kind.label());
        }
        if transition.changed {
            self.cancel_hold_settle(tx);
            self.reset_preview_payload();
            tx.scroll_to_instant("strip", 0.0, 0.0);
            self.timings.start(Wait::Search);
            self.start_search();
        }
        transition.esc.unwrap_or(EscStep::Handled)
    }

    /// Clears the search box while keeping any active filter tabs or scope pills.
    pub(crate) fn clear_search(&mut self, tx: &mut Tx) {
        self.dispatch_filter(FilterEvent::ClearText, tx);
    }

    /// Toggles view layout mode (`Strip` <-> `Stack`).
    pub(crate) fn cycle_view_mode(&mut self, tx: &mut Tx) {
        self.set_view_mode(self.view_mode.next(), tx);
    }

    pub(crate) fn set_view_mode(&mut self, mode: ViewMode, tx: &mut Tx) {
        if self.view_mode == mode {
            return;
        }
        self.view_mode_gen = self.view_mode_gen.wrapping_add(1);
        self.send(WorkerCommand::SetViewMode {
            mode,
            generation: self.view_mode_gen,
        });
        self.apply_view_mode(mode, Some(tx));
    }

    fn apply_view_mode(&mut self, mode: ViewMode, tx: Option<&mut Tx>) {
        self.view_mode = mode;
        if mode == ViewMode::Stack {
            self.preview_open = false;
            self.settings_open = false;
            self.cancel_retention_preview();
        }
        self.place_panel();
        if let (Some(tx), Some(id)) = (tx, self.list.selected()) {
            let scroll_key = if mode == ViewMode::Stack {
                "stack-list"
            } else {
                "strip"
            };
            tx.scroll_into_view_in(scroll_key, id.to_string());
        }
    }

    fn reset_meaning_results(&mut self) {
        self.meaning_gen = self.meaning_gen.wrapping_add(1);
        self.pending_meaning_query = None;
        self.meaning_hits.clear();
        self.list.clear_meaning_cards();
    }

    fn schedule_meaning_search(&mut self, parsed: &ParsedQuery) {
        let embed_query = embedding_query_text(parsed);
        if self.is_open()
            && self.sense_meaning_search
            && embed_query.chars().count() >= MIN_MEANING_QUERY_CHARS
        {
            self.pending_meaning_query = Some(PendingMeaningQuery {
                generation: self.meaning_gen,
                query: embed_query,
                filter: Box::new(parsed.clone()),
                timer_fired: false,
            });
            self.start_timer(Timer::MeaningSearch(self.meaning_gen), MEANING_DEBOUNCE_MS);
        }
    }

    fn dispatch_meaning_search(&self, pending: PendingMeaningQuery) {
        if !self.sense_meaning_search {
            return;
        }
        let exact_len = self.list.exact_len();
        let exclude: Vec<ItemId> = self.list.slots()[..exact_len]
            .iter()
            .map(|s| s.id)
            .collect();
        self.send(WorkerCommand::MeaningSearch {
            generation: pending.generation,
            query: pending.query,
            filter: pending.filter,
            exclude,
            limit: MEANING_RESULT_LIMIT,
        });
    }

    fn on_meaning_results(&mut self, generation: u64, cards: Vec<CardItem>) -> bool {
        if generation != self.meaning_gen || !self.is_open() {
            return false;
        }
        let exact_count = self.list.exact_len();
        let prev_selected = self.list.selected();
        let kept = self.list.set_meaning_cards(cards);
        for card in &kept {
            self.card_cache.insert(Rc::new(card.clone()));
        }
        self.meaning_hits = kept;
        if exact_count == 0 && self.list.selected() != prev_selected {
            self.reset_preview_payload();
            if let Some(id) = self.list.selected().filter(|_| self.preview_open) {
                let complete = self.restore_preview_from_cache(id);
                if !complete {
                    self.send(WorkerCommand::LoadFullPreview { id });
                }
            }
        }
        self.load_pictures();
        self.maybe_prefetch_selected();
        true
    }

    fn check_search_miss_on_capture(&mut self, id: ItemId, created_at_ms: u64) {
        let Some((query, closed_at_ms)) = self.last_failed_search.clone() else {
            return;
        };
        let now_ms = self.clock.now_unix_ms();
        if now_ms.saturating_sub(closed_at_ms) > SEARCH_MISS_WINDOW_MS {
            self.last_failed_search = None;
            return;
        }
        if created_at_ms < closed_at_ms {
            self.last_failed_search = None;
            self.send(WorkerCommand::RecordSearchMiss { query, item_id: id });
        }
    }

    /// Copies a literal plain-text representation directly (e.g. a colour format button).
    pub(crate) fn copy_raw_text(&mut self, value: String, tx: &mut Tx) {
        let items = vec![vec![ClipboardRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: value.into_bytes(),
        }]];
        if self.desktop.write_items(&items) {
            self.picked_in_open = true;
            self.last_failed_search = None;
            self.tell(Notice::Copied, tx);
            if self.is_open() {
                self.hide_shelf(tx);
            }
        } else {
            self.tell(Notice::NotDone(Purpose::Copy, WhyNot::Refused), tx);
        }
    }

    /// Copies a clip stripped down to plain text.
    pub(crate) fn copy_plain_clip(&mut self, id: ItemId) {
        self.copy_clip(id, true);
    }

    /// Toggles the read-only `Reveal characters` view in Preview (never mutates captured bytes).
    pub(crate) fn toggle_reveal_hidden_chars(&mut self) {
        self.reveal_hidden_chars = !self.reveal_hidden_chars;
    }

    /// Tight content-fitted preview pane height (above `SHELF_HEIGHT`).
    #[must_use]
    pub(crate) fn desired_preview_pane_height(&self, item: &CardItem, scale: f32) -> f32 {
        let max_pane = (PREVIEW_HEIGHT - SHELF_HEIGHT).max(PREVIEW_MIN_HEIGHT);
        let shown_text = self
            .preview_full_text
            .as_deref()
            .unwrap_or(item.excerpt.as_str());
        let has_hidden = matches!(
            &item.details,
            shelf_protocol::ItemDetails::Text(_) | shelf_protocol::ItemDetails::Code(_)
        ) && crate::model::has_hidden_or_control_chars(shown_text);
        let extra_passport = usize::from(item.page.is_some())
            + usize::from(self.preview_trail.is_some())
            + usize::from(self.preview_staleness.is_some())
            + usize::from(item.context.is_some())
            + usize::from(item.reply_to_short.is_some())
            + usize::from(item.offers_summary().is_some() || self.on_clipboard_id == Some(item.id))
            + usize::from(has_hidden);
        let passport_pad = (extra_passport as f32) * (PREVIEW_LINE_HEIGHT * scale);
        match &item.details {
            shelf_protocol::ItemDetails::Image(_) => max_pane,
            shelf_protocol::ItemDetails::Colour(_) => {
                (PREVIEW_MIN_HEIGHT + passport_pad).min(max_pane)
            }
            shelf_protocol::ItemDetails::Link(_) => {
                (PREVIEW_LINK_HEIGHT + passport_pad).min(max_pane)
            }
            shelf_protocol::ItemDetails::File(files) => {
                let rows = files.entries.len().clamp(1, 10) as f32;
                (PREVIEW_CHROME_HEIGHT + passport_pad + rows * PREVIEW_LINE_HEIGHT * scale)
                    .clamp(PREVIEW_MIN_HEIGHT, max_pane)
            }
            shelf_protocol::ItemDetails::Text(_) | shelf_protocol::ItemDetails::Code(_) => {
                let visual_lines = if self.preview_full_text.is_some() {
                    self.preview_visual_lines.unwrap_or_else(|| {
                        self.preview_full_text
                            .as_deref()
                            .map_or(0, count_visual_lines)
                    })
                } else {
                    count_visual_lines(&item.excerpt)
                };
                let lines = visual_lines.max(1) as f32;
                (PREVIEW_CHROME_HEIGHT + passport_pad + lines * PREVIEW_LINE_HEIGHT * scale)
                    .clamp(PREVIEW_MIN_HEIGHT, max_pane)
            }
        }
    }

    // Choosing one.

    /// Moves the selection by `delta` cards and brings the new one into view.
    fn move_selection_with_repeat(&mut self, delta: isize, is_repeat: bool, tx: &mut Tx) {
        self.move_on();
        if self.list.step(delta).is_some() {
            self.timings.start(Wait::Step);
            self.show_selected_with_repeat(is_repeat, tx);
        } else if !is_repeat {
            self.cancel_hold_settle(tx);
        }
    }

    /// The person pointed at `id`.
    pub(crate) fn select(&mut self, id: ItemId, tx: &mut Tx) {
        if self.list.selected() == Some(id) {
            self.chose = true;
        } else if self.list.select(id) {
            self.move_on();
            self.show_selected(tx);
        }
    }

    fn select_last(&mut self, tx: &mut Tx) {
        self.move_on();
        self.seek_end(tx);
    }

    /// Loads the next part of the way to the last clip, or selects it once it is there.
    fn seek_end(&mut self, tx: &mut Tx) {
        self.readings.seeking_end =
            self.list.next_page().is_some() || self.mem_next_offset.is_some();
        if self.readings.seeking_end {
            // For `MemIndex`, yield across turns so copies and `Home` get their turn between slices.
            if self.mem_index.is_none() {
                self.load_more(SLICE);
            }
        } else if self
            .list
            .select_index(self.list.len().saturating_sub(1))
            .is_some()
        {
            self.show_selected(tx);
        }
    }

    fn advance_mem_seek_end(&mut self, tx: &mut Tx) {
        if self.mem_next_offset.is_some() {
            self.load_more(SLICE);
        }
        if self.mem_next_offset.is_none() {
            self.readings.seeking_end = false;
            if self
                .list
                .select_index(self.list.len().saturating_sub(1))
                .is_some()
            {
                self.show_selected(tx);
            }
            self.settle_window();
            self.do_what_waited(tx);
            self.load_what_waits();
        }
    }

    /// The person went for another clip, so nothing about the last one may still come up.
    fn move_on(&mut self) {
        self.readings.seeking_end = false;
        self.drop_waiting(|(act, aim)| act.is_for_now() || *aim == Aim::Last);
        self.paste_on_arrival = None;
    }

    /// Forgets keys whose clip will not be found any more. One that would have pasted or opened a
    /// menu is of no use by now. Of any other the person hears that it did nothing.
    fn drop_waiting(&mut self, which: impl Fn(&(Act, Aim)) -> bool) {
        let dropped = self.waiting.extract_if(.., |waiting| which(waiting));
        if dropped.filter(|(act, _)| !act.is_for_now()).count() > 0 {
            self.say_when_open(Notice::NotFoundInTime);
        }
    }

    fn show_selected(&mut self, tx: &mut Tx) {
        self.show_selected_with_repeat(false, tx);
    }

    fn show_selected_with_repeat(&mut self, is_repeat: bool, tx: &mut Tx) {
        self.chose = self.list.selected().is_some();
        self.reset_preview_payload();
        if let Some(id) = self.list.selected() {
            let target = if self.view_mode == ViewMode::Stack {
                "stack-list"
            } else {
                "strip"
            };
            tx.scroll_into_view_in(target, id.to_string());
            let preview_complete = self.preview_open && self.restore_preview_from_cache(id);
            if is_repeat {
                self.schedule_hold_settle(tx);
            } else {
                self.cancel_hold_settle(tx);
                self.maybe_prefetch_selected();
                if self.preview_open && !preview_complete {
                    self.send(WorkerCommand::LoadFullPreview { id });
                }
            }
        } else {
            self.cancel_hold_settle(tx);
        }
    }

    fn maybe_prefetch_selected(&mut self) {
        if !self.is_open() {
            return;
        }
        let Some(selected_idx) = self.list.selected_index() else {
            return;
        };
        if let Some(id) = self.list.selected()
            && self.can_prefetch(id, false)
        {
            self.prefetch_in_flight.insert(id);
            self.send(WorkerCommand::PrefetchContent { id });
        }
        if self.prefetch_in_flight.len() < 2
            && let Some(next_idx) = selected_idx.checked_add(1)
            && let Some(next_id) = self.list.slots().get(next_idx).map(|s| s.id)
            && self.can_prefetch(next_id, true)
        {
            self.prefetch_in_flight.insert(next_id);
            self.send(WorkerCommand::PrefetchContent { id: next_id });
        }
    }

    fn can_prefetch(&self, id: ItemId, require_loaded: bool) -> bool {
        if self.prefetched.contains(id) || self.prefetch_in_flight.contains(&id) {
            return false;
        }
        if !matches!(self.whereabouts(id), Whereabouts::Here) {
            return false;
        }
        match self.list.card(id) {
            Some(card) => card.estimated_bytes <= MAX_PREFETCH_BYTES,
            None => !require_loaded,
        }
    }

    /// A click selects a card, and a click on the selected one pastes it.
    pub(crate) fn click_card(&mut self, id: ItemId, tx: &mut Tx) {
        if self.list.selected() == Some(id) {
            self.paste_clip(id, false, tx);
        } else {
            self.select(id, tx);
        }
    }

    /// What a key pressed now would go by.
    pub(crate) fn seen(&self) -> Seen {
        let awaiting = self.readings.awaiting;
        let up_for_ms = self.clock.now_unix_ms().saturating_sub(self.shown_at_ms);
        Seen {
            ringed: self.list.selected(),
            chose: self.chose,
            is_outdated: awaiting && self.shown != self.readings.searched,
            is_unread: awaiting && up_for_ms < SEEN_MS,
            seeking_end: self.readings.seeking_end,
        }
    }

    /// A key about a clip was pressed. Returns whether there was a clip for it, or may be soon.
    fn press(&mut self, act: Act, pointer: Pointer, tx: &mut Tx) -> bool {
        if tx.key_repeat() {
            return true;
        }
        self.cancel_hold_settle(tx);
        self.search_if_edited(tx);
        let seen = self.seen();
        let numbered = |at: usize| match &self.numbered {
            Some(ids) => ids.get(at).copied(),
            None => self.list.slots().get(at).map(|s| s.id),
        };
        let Some(aim) = seen.aim(act, pointer, numbered) else {
            return false;
        };
        self.waiting.push((act, aim));
        self.do_what_waited(tx);
        self.load_what_waits();
        true
    }

    /// Does every key whose clip is known and loaded by now.
    fn do_what_waited(&mut self, tx: &mut Tx) {
        let is_ready = |s: &Self, aim| {
            s.is_found(aim) && s.clip_at(aim).is_none_or(|id| !s.list.lacks_card(id))
        };
        while let Some(at) = self.waiting.iter().position(|w| is_ready(self, w.1)) {
            // An act may drop what was pressed before it, and never what was pressed after.
            let mut later = self.waiting.split_off(at);
            let (act, aim) = later.remove(0);
            if let Some(id) = self.clip_at(aim) {
                self.act(act, id, tx);
            }
            self.waiting.append(&mut later);
        }
    }

    /// Asks for the cards that keys are waiting for.
    fn load_what_waits(&self) {
        let found = self.waiting.iter().filter(|w| self.is_found(w.1));
        let ids: Vec<ItemId> = found.filter_map(|w| self.clip_at(w.1)).collect();
        if !ids.is_empty() {
            self.send(WorkerCommand::LoadCards { ids });
        }
    }

    /// Whether the place `aim` points at has been listed.
    const fn is_found(&self, aim: Aim) -> bool {
        match aim {
            Aim::Clip(_) => true,
            Aim::Nth(_) | Aim::Newest { .. } => !self.readings.awaiting,
            Aim::Last => !self.readings.awaiting && !self.readings.seeking_end,
        }
    }

    /// The clip there now, if any.
    fn clip_at(&self, aim: Aim) -> Option<ItemId> {
        let slots = self.list.slots();
        let slot = match aim {
            Aim::Clip(id) => return Some(id),
            Aim::Nth(at) => slots.get(at),
            Aim::Newest { .. } => slots.first(),
            Aim::Last => slots.last(),
        };
        slot.map(|s| s.id)
    }

    fn act(&mut self, act: Act, id: ItemId, tx: &mut Tx) {
        match act {
            Act::Paste { plain } => self.paste_clip(id, plain, tx),
            Act::Copy => self.copy_clip(id, false),
            Act::Delete => self.delete(id, tx),
            Act::OpenPage => {
                self.open_page(id);
            }
            Act::ToggleStar | Act::OpenMenu => match self.list.card(id).map(|c| c.is_saved) {
                Some(saved) if act == Act::ToggleStar => self.set_saved(id, !saved),
                Some(_) => self.open_menu(id, id.to_string(), tx),
                None => self.say(Notice::Gone),
            },
        }
    }

    /// Whether to show on the first cards which number pastes them.
    pub(crate) fn show_numbers(&mut self, show: bool) {
        self.numbered = show.then(|| {
            let first = self.list.slots().iter().take(NUMBERED);
            first.map(|slot| slot.id).collect()
        });
    }

    pub(crate) const fn numbers_shown(&self) -> bool {
        self.numbered.is_some()
    }

    /// The number shown on `id`, counted from 1.
    pub(crate) fn number_of(&self, id: ItemId) -> Option<usize> {
        let at = self.numbered.as_ref()?.iter().position(|n| *n == id)?;
        Some(at + 1)
    }

    // Pasting.

    fn paste_clip(&mut self, id: ItemId, plain_only: bool, tx: &mut Tx) {
        let loading = Some(Paste::Loading { id, plain_only });
        if self.paste == loading {
            return;
        }
        // The last one chosen counts.
        self.paste = None;
        self.select(id, tx);
        match self.whereabouts(id) {
            Whereabouts::Here => {}
            Whereabouts::Away(Away { device: None, .. }) => {
                return self.say(Notice::NotDone(Purpose::Paste, WhyNot::NotHere));
            }
            Whereabouts::Coming { .. } | Whereabouts::Offline(_) => {
                match self.paste_on_arrival {
                    Some((wanted, _, at)) if wanted == id && self.is_prompt(at) => {
                        self.paste_on_arrival = Some((id, plain_only, at));
                    }
                    _ => self.cancel_fetch(id),
                }
                return;
            }
            Whereabouts::Gone(_) | Whereabouts::Changed(_) => {
                return self.say(Notice::CannotFetch);
            }
            Whereabouts::Away(_) | Whereabouts::Failed(_) => {
                self.dismiss_notice(tx);
                self.paste_on_arrival = Some((id, plain_only, self.clock.now_unix_ms()));
                return self.fetch(id);
            }
        }
        tx.haptic(Haptic::Impact(ImpactStrength::Light));
        self.dismiss_notice(tx);
        self.timings.start(Wait::Paste);
        // Zero-hop fast path: paste straight from the multi-slot speculative RAM prefetch cache.
        if !plain_only && let Some(items) = self.prefetched.get_cloned(id) {
            self.apply_paste_content(id, Ok(items), tx);
            return;
        }
        self.paste = loading;
        self.send(WorkerCommand::LoadContent {
            id,
            plain_only,
            purpose: Purpose::Paste,
        });
    }

    /// What to put on the clipboard, or the reason there is nothing.
    fn unpack(&mut self, content: Content) -> Result<Vec<Vec<ClipboardRepresentation>>, WhyNot> {
        let why = match content {
            Content::Ready(items) => return Ok(items),
            Content::NoPlainText => return Err(WhyNot::NoPlainText),
            Content::NotHere => WhyNot::NotHere,
            Content::Gone => WhyNot::Deleted,
        };
        // The card said otherwise, so it is out of date.
        self.refresh();
        Err(why)
    }

    fn on_paste_content(&mut self, id: ItemId, plain_only: bool, content: Content, tx: &mut Tx) {
        // The panel was closed or something else chosen since. Never paste late.
        if self.paste != Some(Paste::Loading { id, plain_only }) {
            return;
        }
        self.paste = None;
        let put = self.unpack(content);
        self.apply_paste_content(id, put, tx);
    }

    fn apply_paste_content(
        &mut self,
        id: ItemId,
        put: Result<Vec<Vec<ClipboardRepresentation>>, WhyNot>,
        tx: &mut Tx,
    ) {
        let put = put.and_then(|items| match self.desktop.write_items(&items) {
            true => Ok(()),
            false => Err(WhyNot::Refused),
        });
        if let Err(why) = put {
            self.timings.cancel(Wait::Paste);
            return self.say(Notice::NotDone(Purpose::Paste, why));
        }
        self.picked_in_open = true;
        self.last_failed_search = None;
        self.on_clipboard_id = Some(id);
        self.on_clipboard_mark = Some(self.clipboard_mark());
        let target = self.previous_app_pid;
        self.hide_panel(tx, CloseReason::Paste);
        if let Some(pid) = target
            && self.desktop.front_pid() != Some(pid)
        {
            self.desktop.activate(pid);
        }
        let started_ms = self.clock.now_unix_ms();
        self.paste = Some(Paste::Leaving {
            id,
            target,
            checks_left: PASTE_CHECKS_CAP,
            started_ms,
            deadline_ms: started_ms.saturating_add(PASTE_DEADLINE_MS),
            may_press_keys: self.desktop.may_press_keys(),
        });
        self.finish_paste(false, tx);
    }

    /// Presses the paste keys as soon as the target app has the keyboard, and never otherwise.
    ///
    /// `waited` is false on the first look, straight after hiding. The window has not left the
    /// screen yet then, so keys would land in Shelf unless it has already lost focus.
    fn finish_paste(&mut self, waited: bool, tx: &mut Tx) {
        let Some(Paste::Leaving {
            id,
            target,
            checks_left,
            started_ms,
            deadline_ms,
            may_press_keys,
        }) = self.paste
        else {
            return;
        };
        let target_in_front = match target {
            Some(pid) => self.desktop.front_pid() == Some(pid),
            None => !self.desktop.knows_front_app,
        };
        // A window that is hidden may never say that it lost the keyboard. Time passing says nothing.
        let left = !self.has_keyboard || (waited && self.is_off_screen());
        if left && (target_in_front || !may_press_keys) {
            self.paste = None;
            // Without permission nothing is pressed. On Linux asking anyway is what tells the person.
            let outcome = if may_press_keys || cfg!(target_os = "linux") {
                self.desktop.press_paste()
            } else {
                None
            };
            match outcome {
                Some(PasteOutcome::Pasted) => {
                    self.timings.end(Wait::Paste);
                    self.record_paste(id, target);
                }
                Some(PasteOutcome::PastedDuringSecureInput) => {
                    self.timings.end(Wait::Paste);
                    self.record_paste(id, target);
                    self.tell(Notice::SecureInput, tx);
                }
                // The Linux backend has already said this with a desktop notification.
                Some(PasteOutcome::CopiedOnlyNoAccessibility) if cfg!(target_os = "linux") => {
                    self.timings.cancel(Wait::Paste);
                }
                Some(PasteOutcome::CopiedOnlyNoAccessibility) | None => {
                    self.timings.cancel(Wait::Paste);
                    self.tell(Notice::MayNotPressKeys, tx);
                }
            }
        } else if checks_left == 0 || self.clock.now_unix_ms() >= deadline_ms {
            self.paste = None;
            self.timings.cancel(Wait::Paste);
            self.tell(Notice::PasteYourself, tx);
        } else {
            let now_ms = self.clock.now_unix_ms();
            let delay_ms = paste_poll_delay_ms(
                now_ms.saturating_sub(started_ms),
                deadline_ms.saturating_sub(now_ms),
            );
            self.paste = Some(Paste::Leaving {
                id,
                target,
                checks_left: checks_left - 1,
                started_ms,
                deadline_ms,
                may_press_keys,
            });
            self.start_timer(Timer::PasteCheck, delay_ms);
        }
    }

    fn record_paste(&self, id: ItemId, target: Option<i32>) {
        let (app_bundle_id, app_name) =
            match target.and_then(|pid| self.desktop.app_identity_for_pid(pid)) {
                Some((bundle, name)) => (bundle, Some(name)),
                None => (None, self.invoked_app_name.clone()),
            };
        self.send(WorkerCommand::RecordPaste {
            id,
            app_bundle_id,
            app_name,
        });
    }

    fn is_off_screen(&self) -> bool {
        self.app_handle.as_ref().is_some_and(|h| !h.is_visible())
    }

    // Copying.

    fn clipboard_mark(&self) -> ClipboardMark {
        let counted = self.desktop.clipboard_version();
        counted.map_or(
            ClipboardMark::Heard(self.copies_heard),
            ClipboardMark::Counted,
        )
    }

    /// Puts a clip on the clipboard and leaves everything else as it is.
    fn copy_clip(&mut self, id: ItemId, plain_only: bool) {
        let copying = Copying {
            id,
            plain_only,
            mark: self.clipboard_mark(),
            open_gen: self.open_gen,
        };
        match self.whereabouts(id) {
            Whereabouts::Here => {
                self.copying = Some(copying);
                self.send(WorkerCommand::LoadContent {
                    id,
                    plain_only,
                    purpose: Purpose::Copy,
                });
            }
            Whereabouts::Away(Away { device: None, .. }) => {
                self.say(Notice::NotDone(Purpose::Copy, WhyNot::NotHere));
            }
            Whereabouts::Gone(_) | Whereabouts::Changed(_) => self.say(Notice::CannotFetch),
            place => {
                if matches!(place, Whereabouts::Away(_) | Whereabouts::Failed(_)) {
                    self.fetch(id);
                }
                self.copying = Some(copying);
                self.say(Notice::CopiesOnArrival);
            }
        }
    }

    fn on_copy_content(&mut self, id: ItemId, plain_only: bool, content: Content, tx: &mut Tx) {
        // Asked for again, with or without its formatting. The last one counts.
        let is_this = |c: &mut Copying| c.id == id && c.plain_only == plain_only;
        let Some(copying) = self.copying.take_if(is_this) else {
            return;
        };
        if copying.mark != self.clipboard_mark() {
            return self.tell(Notice::NotDone(Purpose::Copy, WhyNot::Overtaken), tx);
        }
        let put = self
            .unpack(content)
            .and_then(|items| match self.desktop.write_items(&items) {
                true => Ok(()),
                false => Err(WhyNot::Refused),
            });
        match put {
            Ok(()) => {
                self.picked_in_open = true;
                self.last_failed_search = None;
                self.on_clipboard_id = Some(id);
                self.on_clipboard_mark = Some(self.clipboard_mark());
                self.order_changed = true;
                self.send(WorkerCommand::Copied { id });
                self.tell(Notice::Copied, tx);
                if self.is_open() && copying.open_gen == self.open_gen {
                    self.hide_shelf(tx);
                }
            }
            Err(why) => self.tell(Notice::NotDone(Purpose::Copy, why), tx),
        }
    }

    // The menu on a card.

    pub(crate) fn open_menu(&mut self, id: ItemId, anchor: impl Into<PopupAnchor>, tx: &mut Tx) {
        // One at a time: an answer to the first would be taken for an answer to the second.
        if self.menu.is_some() {
            return;
        }
        let Some(card) = self.list.card(id) else {
            return;
        };
        let menu = CardMenu::new(card, self.whereabouts(id));
        tx.popup_menu(menu.native(), anchor, |s: &mut Self, picked, tx| {
            s.on_menu_pick(picked.and_then(Action::from_title), tx);
        });
        self.menu = Some(menu);
    }

    /// The system has no menu of its own, so Shelf draws it at the place it was asked for.
    pub(crate) fn draw_menu(&mut self, request: PopupMenuRequest, tx: &mut Tx) {
        if let Some(menu) = &mut self.menu {
            let at = request.point();
            menu.drawn_at = Some((at.x, at.y));
        } else {
            // Rune asks here for its own menus too, such as the search box's. Those keys work
            // without one.
            tx.resolve_popup_menu(None);
        }
    }

    pub(crate) fn close_menu(&mut self, tx: &mut Tx) {
        tx.resolve_popup_menu(None);
        self.menu = None;
    }

    /// Keys while a drawn menu is open. Returns whether the menu took the key.
    fn on_menu_key(&mut self, ev: &KeyEvent, tx: &mut Tx) -> bool {
        let Some(menu) = self.menu.as_mut().filter(|m| m.drawn_at.is_some()) else {
            return false;
        };
        match ev.key {
            Key::Down | Key::Up => menu.step(ev.key == Key::Down),
            Key::Tab => menu.step(!ev.mods.shift),
            Key::Home => menu.lit = Some(0),
            Key::End => menu.lit = menu.actions.len().checked_sub(1),
            Key::Enter => {
                if let Some(action) = menu.lit_action() {
                    tx.resolve_popup_menu(Some(action.title()));
                }
            }
            _ => {
                self.close_menu(tx);
                return true;
            }
        }
        // Large text can make the menu taller than the window.
        if let Some(action) = menu.lit_action() {
            tx.scroll_into_view_in("card-menu", action.key());
        }
        true
    }

    fn on_menu_pick(&mut self, action: Option<Action>, tx: &mut Tx) {
        let Some(CardMenu { id, .. }) = self.menu.take() else {
            return;
        };
        match action {
            Some(Action::Paste) => self.paste_clip(id, false, tx),
            Some(Action::PastePlain) => self.paste_clip(id, true, tx),
            Some(Action::Copy) => self.copy_clip(id, false),
            Some(Action::CopyPlain) => self.copy_clip(id, true),
            Some(Action::OpenPage) => {
                self.open_page(id);
            }
            Some(Action::Star) => self.set_saved(id, true),
            Some(Action::Unstar) => self.set_saved(id, false),
            Some(Action::Delete) => self.delete(id, tx),
            None => {}
        }
        // A system menu can take the keyboard while it is up. If it has not come back shortly, the
        // person went to another app, which closes the shelf as it would have without a menu.
        if self.panel == Panel::Waiting {
            self.wait_for_keyboard(KEYBOARD_BACK_WITHIN_MS);
        }
    }

    /// Opens the page a clip was copied from, at the copied words. Returns whether it has one.
    pub(crate) fn open_page(&self, id: ItemId) -> bool {
        let has_page = self.list.card(id).is_some_and(|card| card.page.is_some());
        if has_page {
            self.send(WorkerCommand::LoadPage { id });
        }
        has_page
    }

    // Clips whose content is on another device.

    /// Where the content of a listed clip is.
    pub(crate) fn whereabouts(&self, id: ItemId) -> Whereabouts<'_> {
        self.list
            .card(id)
            .map_or(Whereabouts::Here, |card| self.whereabouts_of(card))
    }

    /// The same for a card at hand, without looking for it in the list.
    pub(crate) fn whereabouts_of<'a>(&'a self, card: &'a CardItem) -> Whereabouts<'a> {
        Whereabouts::of(card.away.as_ref(), self.fetches.get(&card.id))
    }

    fn is_prompt(&self, asked_at_ms: u64) -> bool {
        self.clock.now_unix_ms().saturating_sub(asked_at_ms) <= PASTE_ON_ARRIVAL_MS
    }

    fn fetch(&mut self, id: ItemId) {
        self.fetches.insert(
            id,
            FetchState::Fetching {
                received_bytes: 0,
                total_bytes: 0,
            },
        );
        self.send(WorkerCommand::StartFetch { id });
    }

    fn cancel_fetch(&mut self, id: ItemId) {
        self.fetches.remove(&id);
        self.copying.take_if(|c| c.id == id);
        self.paste_on_arrival = None;
        self.send(WorkerCommand::CancelFetch { id });
    }

    fn on_fetch(&mut self, id: ItemId, state: FetchState, tx: &mut Tx) {
        match state {
            FetchState::Done => {
                self.fetches.remove(&id);
                self.invalidate_item_caches(id);
                self.list.edit_card(id, |card| card.away = None);
                self.read_afresh();
                self.on_arrival(id, tx);
            }
            // The person's own word is not answered. This is because the clip was deleted.
            FetchState::Cancelled => {
                self.fetches.remove(&id);
                if self.stop_wanting(id) {
                    self.tell(Notice::Gone, tx);
                }
            }
            // The person cancelled, and this was already on its way.
            FetchState::Fetching { .. } | FetchState::Offline
                if !self.fetches.contains_key(&id) => {}
            state if has_failed(&state) => {
                if self.stop_wanting(id) {
                    let notice = match &state {
                        FetchState::Failed { message } => Notice::FetchFailed(message.clone()),
                        _ => Notice::CannotFetch,
                    };
                    self.tell(notice, tx);
                }
                self.fetches.insert(id, state);
            }
            state => {
                self.fetches.insert(id, state);
            }
        }
    }

    /// Nothing is pasted or copied when `id` arrives. Returns whether something would have been.
    fn stop_wanting(&mut self, id: ItemId) -> bool {
        let to_paste = self.paste_on_arrival.take_if(|(wanted, ..)| *wanted == id);
        let to_copy = self.copying.take_if(|c| c.id == id);
        to_paste.is_some() || to_copy.is_some()
    }

    fn on_arrival(&mut self, id: ItemId, tx: &mut Tx) {
        if let Some(copying) = self.copying.filter(|c| c.id == id) {
            if copying.mark == self.clipboard_mark() {
                self.send(WorkerCommand::LoadContent {
                    id,
                    plain_only: copying.plain_only,
                    purpose: Purpose::Copy,
                });
            } else {
                self.copying = None;
                self.tell(Notice::NotDone(Purpose::Copy, WhyNot::Overtaken), tx);
            }
        }
        let asked = self.paste_on_arrival.take_if(|(wanted, ..)| *wanted == id);
        if !self.is_open() || self.list.selected() != Some(id) {
            return;
        }
        if self.preview_open {
            self.send(WorkerCommand::LoadFullPreview { id });
        }
        if let Some((_, plain_only, at)) = asked {
            if self.is_prompt(at) {
                self.paste_clip(id, plain_only, tx);
            } else {
                self.say(Notice::Landed);
            }
        }
    }

    /// Puts a fetch in `state` without a worker, for scenes.
    pub(crate) fn on_fetch_for_scene(&mut self, id: ItemId, state: FetchState) {
        self.fetches.insert(id, state);
    }

    /// Answers the device the person was shown, which need not be the first in line any more.
    pub(crate) fn answer_pairing(&mut self, endpoint_id: String, allow: bool) {
        self.pairing.retain(|p| p.endpoint_id != endpoint_id);
        self.send(WorkerCommand::AnswerPairing { endpoint_id, allow });
    }

    // Keeping and deleting.

    fn set_saved(&mut self, id: ItemId, saved: bool) {
        self.invalidate_item_render_and_preview(id);
        self.list.edit_card(id, |card| card.is_saved = saved);
        self.list.hold(id);
        self.change(WorkerCommand::ToggleSaved { id, saved });
    }

    /// Takes a clip away, with ten seconds to change your mind.
    pub(crate) fn delete(&mut self, id: ItemId, tx: &mut Tx) {
        self.invalidate_item_caches(id);
        // Pressed just before, when this clip had the ring.
        let ringed = Some(id);
        let sooner = |w: &mut (Act, Aim)| w.1 == Aim::Newest { ringed };
        let sooner: Vec<_> = self.waiting.extract_if(.., sooner).collect();
        for (act, _) in sooner {
            self.act(act, id, tx);
        }
        let slot = self.list.remove(id);
        self.show_numbers(self.numbers_shown());
        if self.fetches.contains_key(&id) {
            self.cancel_fetch(id);
        }
        let now = self.clock.now_unix_ms();
        self.deleted.retain(|d| d.until_ms > now);
        self.deleted.push(Deleted {
            id,
            slot,
            until_ms: now + UNDO_WINDOW_MS,
        });
        self.show_selected(tx);
        self.change(WorkerCommand::DeleteItem { id });
        self.say(Notice::Deleted);
    }

    /// Brings back the last clip deleted, if there is still time. Returns whether there was one.
    fn undo_delete(&mut self, tx: &mut Tx) -> bool {
        // The last delete may still be waiting for its clip.
        if let Some(at) = self.waiting.iter().rposition(|w| w.0 == Act::Delete) {
            self.waiting.remove(at);
            return true;
        }
        let now = self.clock.now_unix_ms();
        self.deleted.retain(|d| d.until_ms > now);
        let Some(Deleted { id, slot, .. }) = self.deleted.pop() else {
            return false;
        };
        if let Some(slot) = slot
            && !self.list.contains(id)
        {
            self.list.insert(slot);
            self.show_numbers(self.numbers_shown());
        }
        self.dismiss_notice(tx);
        self.select(id, tx);
        self.change(WorkerCommand::RestoreItem { id });
        true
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

    /// Opens the system page where Shelf can be allowed to press the paste keys.
    pub(crate) fn open_accessibility_settings(&mut self, tx: &mut Tx) {
        const PAGE: &str =
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
        if tx.open_url(PAGE).is_ok() {
            self.dismiss_notice(tx);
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

    fn reset_active_scroll(&self, tx: &mut Tx) {
        let scroll_key = if self.view_mode == ViewMode::Stack {
            "stack-list"
        } else {
            "strip"
        };
        tx.scroll_to_instant(scroll_key, 0.0, 0.0);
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

    /// Restores facet metadata from `MemIndex` after idle cache eviction without
    /// replacing `self.list` or disturbing the user's preserved scroll position.
    fn refresh_facets_from_mem_index(&mut self) {
        let Some(idx) = self.mem_index.clone() else {
            self.dirty_while_hidden = true;
            return;
        };
        let guard = match idx.try_read() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                self.dirty_while_hidden = true;
                return;
            }
        };
        let search = self.current_search();
        let parsed = self.parse_local_search(&search);
        self.has_other_device_clips = guard.has_other_device_clips();
        let res = guard.search_with_options(
            &parsed,
            None,
            0,
            0,
            SearchOptions {
                include_facets: true,
                include_day_histogram: false,
            },
        );
        drop(guard);
        self.match_count = Some(res.total_matches);
        self.match_oldest_ms = res.oldest_ms;
        self.match_newest_ms = res.newest_ms;
        self.saved_count = res.saved_count;
        self.top_apps = res.top_apps;
        self.top_sites = res.top_sites;
        self.top_langs = res.top_langs;
        self.top_devices = res.top_devices;
        let next_terms = parsed.highlight_terms();
        if next_terms != self.highlight_terms {
            self.highlight_terms = next_terms;
            self.terms_rev = self.terms_rev.wrapping_add(1);
        }
        if search.0.text.is_empty() && !search.0.is_narrowed() {
            self.total_active = u64::try_from(res.total_matches).unwrap_or(u64::MAX);
        }
    }

    /// Releases decoded textures, transient caches, GPU budget and SQLite scratch pages after
    /// the panel has remained hidden past [`IDLE_EVICT_AFTER_MS`].
    pub(crate) fn evict_idle_caches(&mut self) {
        if self.is_open() {
            return;
        }
        self.idle_evict_at_ms = None;
        let past_reopen_grace = self
            .hidden_at_ms
            .is_some_and(|at| self.clock.now_unix_ms().saturating_sub(at) >= REOPEN_RESET_AFTER_MS);
        if past_reopen_grace || self.scroll_reset_pending {
            let had_query = self.filters.is_narrowed() || !self.search_edit.text.is_empty();
            self.filters.apply(FilterEvent::ResetAll);
            self.search_edit = TextEdit::new("");
            self.chose = false;
            self.list.rewind();
            self.on_screen = 0..self.on_screen.len();
            self.scroll_reset_pending = true;
            if had_query {
                self.dirty_while_hidden = true;
            }
        }
        // Keep pictures and card metadata around the visible range warm (`0..FIRST_SCREEN` after
        // a reset, or the preserved scroll window while inside the 60 s reopen grace) so reopening
        // does not stall waiting on `LoadCards` or `LoadPictures`.
        let keep_start = self.on_screen.start.min(self.list.len());
        let keep_end = self
            .on_screen
            .end
            .max(keep_start.saturating_add(FIRST_SCREEN))
            .min(self.list.len());
        let (thumbs, icons) = self.pictures_in(keep_start..keep_end);
        self.thumbs.keep_only(&thumbs);
        self.icons.keep_only(&icons);
        let first_end = FIRST_SCREEN.min(self.list.len());
        let slots = self.list.slots();
        let mut keep_cards = HashSet::with_capacity(first_end + (keep_end - keep_start));
        for slot in &slots[..first_end] {
            keep_cards.insert(slot.id);
        }
        for slot in &slots[keep_start..keep_end] {
            keep_cards.insert(slot.id);
        }
        self.card_cache.retain_ids(&keep_cards);
        self.preview_image = None;
        self.clear_and_shrink_derived_caches();
        self.reset_preview_payload();
        self.top_apps.clear();
        self.top_apps.shrink_to_fit();
        self.top_sites.clear();
        self.top_sites.shrink_to_fit();
        self.top_langs.clear();
        self.top_langs.shrink_to_fit();
        self.top_devices.clear();
        self.top_devices.shrink_to_fit();
        if !self.highlight_terms.is_empty() {
            self.terms_rev = self.terms_rev.wrapping_add(1);
        }
        self.highlight_terms.clear();
        self.highlight_terms.shrink_to_fit();
        if self.shown.is_some() {
            self.facets_evicted_while_hidden = true;
        }
        if let Some(idx) = &self.mem_index
            && let Ok(guard) = idx.try_read()
        {
            guard.clear_search_cache();
        }
        self.send(WorkerCommand::TrimMemory);
        shelf_platform::memory::release_unused_heap();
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
    pub(crate) fn card_cache_contains(&self, id: ItemId) -> bool {
        self.card_cache.map.contains_key(&id)
    }

    #[cfg(test)]
    pub(crate) fn card_cache_len(&self) -> usize {
        self.card_cache.map.len()
    }

    #[cfg(test)]
    pub(crate) fn pending_status_refresh(&self) -> bool {
        self.pending_status_refresh.get()
    }

    /// Lets go of what is not needed. Invoked on hide and by Rune's rest, trim and memory-warning
    /// hooks. While hidden the first screen's pictures stay, unless memory is short.
    pub(crate) fn trim_memory(&mut self, urgent: bool) -> bool {
        if !self.is_open() {
            if urgent {
                self.evict_idle_caches();
                self.card_cache.clear_and_shrink();
                return false;
            }
            let past_reopen_grace = self.hidden_at_ms.is_some_and(|at| {
                self.clock.now_unix_ms().saturating_sub(at) >= REOPEN_RESET_AFTER_MS
            });
            let (keep_start, keep_end) = if past_reopen_grace || self.scroll_reset_pending {
                let end = FIRST_SCREEN.max(self.on_screen.len()).min(self.list.len());
                (0, end)
            } else {
                let start = self.on_screen.start.min(self.list.len());
                let end = self
                    .on_screen
                    .end
                    .max(start.saturating_add(FIRST_SCREEN))
                    .min(self.list.len());
                (start, end)
            };
            let (thumbs, icons) = self.pictures_in(keep_start..keep_end);
            self.thumbs.keep_only(&thumbs);
            self.icons.keep_only(&icons);
            return false;
        }
        if urgent {
            self.send(WorkerCommand::TrimMemory);
        }
        false
    }

    // Preview.

    /// Clears preview state and loaded preview payload without resizing the panel.
    fn clear_preview_state(&mut self) {
        self.preview_open = false;
        self.reset_preview_payload();
    }

    /// Closes the quick preview and releases what it had loaded.
    pub(crate) fn close_preview(&mut self) {
        if self.preview_open {
            self.clear_preview_state();
            if self.is_open() {
                self.place_panel();
            }
        }
    }

    pub(crate) fn toggle_preview(&mut self) {
        if self.preview_open {
            self.close_preview();
            return;
        }
        let Some(id) = self.list.selected() else {
            return;
        };
        // They are about to read this one, so it keeps the ring.
        self.chose = true;
        self.preview_open = true;
        self.settings_open = false;
        self.cancel_retention_preview();
        let complete = self.restore_preview_from_cache(id);
        self.place_panel();
        if self.preview_needs_bytes(id)
            && matches!(self.whereabouts(id), Whereabouts::Away(away) if away.device.is_some())
        {
            self.fetch(id);
        }
        if !complete {
            self.send(WorkerCommand::LoadFullPreview { id });
        }
    }

    /// A file's preview is its name, size and thumbnail, which are already here.
    fn preview_needs_bytes(&self, id: ItemId) -> bool {
        self.list
            .card(id)
            .is_some_and(|c| c.kind != ContentKind::File)
    }

    fn reset_preview_payload(&mut self) {
        self.preview_full_text = None;
        self.preview_spans = None;
        self.preview_image = None;
        self.preview_trail = None;
        self.preview_staleness = None;
        self.preview_visual_lines = None;
        self.reveal_hidden_chars = false;
    }

    fn invalidate_item_render_and_preview(&mut self, id: ItemId) {
        self.card_cache.remove(id);
        self.preview_cache.remove_id(id);
        self.span_cache.borrow_mut().remove_id(id);
        self.card_render_cache.borrow_mut().remove_id(id);
        self.extra_facts_cache.borrow_mut().remove_id(id);
    }

    fn invalidate_item_caches(&mut self, id: ItemId) {
        self.invalidate_item_render_and_preview(id);
        self.prefetched.remove(id);
        self.prefetch_in_flight.remove(&id);
    }

    fn clear_derived_caches(&mut self) {
        self.card_cache.clear();
        self.preview_cache.clear();
        self.span_cache.borrow_mut().clear();
        self.card_render_cache.borrow_mut().clear();
        self.extra_facts_cache.borrow_mut().clear();
        self.prefetched.clear();
        self.prefetch_in_flight.clear();
    }

    fn clear_and_shrink_derived_caches(&mut self) {
        self.preview_cache.clear_and_shrink();
        self.span_cache.borrow_mut().clear_and_shrink();
        self.card_render_cache.borrow_mut().clear_and_shrink();
        self.extra_facts_cache.borrow_mut().clear_and_shrink();
        self.prefetched.clear_and_shrink();
        self.prefetch_in_flight.clear();
        self.prefetch_in_flight.shrink_to_fit();
    }

    fn restore_preview_from_cache(&mut self, id: ItemId) -> bool {
        let Some(at) = self.list.position(id) else {
            return false;
        };
        let recency_ms = self.list.slots()[at].recency_ms;
        let Some(entry) = self.preview_cache.get_cloned(id, recency_ms) else {
            return false;
        };
        let complete = entry.is_complete();
        self.preview_full_text = entry.text;
        self.preview_spans = entry.spans;
        self.preview_image = entry.image;
        self.preview_trail = entry.trail;
        self.preview_staleness = entry.staleness;
        self.preview_visual_lines = entry.visual_lines;
        complete
    }

    fn has_complete_preview(&self, id: ItemId) -> bool {
        let Some(at) = self.list.position(id) else {
            return false;
        };
        self.preview_cache
            .is_complete(id, self.list.slots()[at].recency_ms)
    }

    fn schedule_hold_settle(&mut self, tx: &mut Tx) {
        self.hold_settle_at_ms = Some(self.clock.now_unix_ms().saturating_add(HOLD_SETTLE_MS));
        tx.wake_after_key(HOLD_SETTLE_WAKE_KEY, Duration::from_millis(HOLD_SETTLE_MS));
    }

    fn cancel_hold_settle(&mut self, tx: &mut Tx) {
        if self.hold_settle_at_ms.take().is_some() {
            tx.cancel_wake(HOLD_SETTLE_WAKE_KEY);
        }
    }

    fn flush_hold_settle(&mut self) -> bool {
        if !self.is_open() {
            self.hold_settle_at_ms = None;
            return false;
        }
        self.hold_settle_at_ms = None;
        self.maybe_prefetch_selected();
        if self.preview_open
            && let Some(id) = self.list.selected()
            && !self.has_complete_preview(id)
        {
            self.send(WorkerCommand::LoadFullPreview { id });
        }
        false
    }

    /// Returns cached merged syntax + search highlight spans (or base spans directly when no
    /// highlight terms are active).
    #[must_use]
    pub(crate) fn merged_spans_cached(
        &self,
        target: SpanTarget,
        text: &str,
        base: Option<&SharedSpans>,
        mono: bool,
        look: &Look,
    ) -> Option<Rc<[Span]>> {
        let base_rc =
            base.map(|(on_dark, on_light)| Rc::clone(if look.dark { on_dark } else { on_light }));
        if self.highlight_terms.is_empty() {
            return base_rc;
        }
        let key = SpanKey {
            target,
            dark: look.dark,
            terms_rev: self.terms_rev,
        };
        if let Some(cached) = self.span_cache.borrow_mut().get(key) {
            return cached.or(base_rc);
        }
        let computed: Option<Rc<[Span]>> =
            merged_highlight_spans(text, base, &self.highlight_terms, mono, look).map(Rc::from);
        self.span_cache.borrow_mut().insert(key, computed.clone());
        computed.or(base_rc)
    }

    /// Returns cached formatted card strings (`age`, `spoken`, `micro_fact`, `context_label`).
    #[must_use]
    pub(crate) fn card_strings_cached(
        &self,
        item: &CardItem,
        recency_ms: u64,
        away: Option<&str>,
    ) -> CardStrings {
        if let Some(hit) =
            self.card_render_cache
                .borrow_mut()
                .get(item.id, recency_ms, self.now_ms, away)
        {
            return hit;
        }
        let age: Rc<str> = Rc::from(format_age(recency_ms, self.now_ms));
        let spoken: Rc<str> = Rc::from(item.spoken(&age, away));
        let micro_fact: Option<Rc<str>> = item.micro_fact(self.now_ms).map(Rc::from);
        let context_label: Option<Rc<str>> = item.context_label().map(Rc::from);
        let strings = CardStrings {
            age,
            spoken,
            micro_fact,
            context_label,
        };
        self.card_render_cache.borrow_mut().insert(
            item.id,
            recency_ms,
            self.now_ms,
            away,
            strings.clone(),
        );
        strings
    }

    /// Returns cached `shelf_core::preview_extra_facts` output for the preview passport.
    #[must_use]
    pub(crate) fn preview_extra_facts_cached(
        &self,
        id: ItemId,
        recency_ms: u64,
        details: &shelf_protocol::ItemDetails,
        full_text: &str,
        has_full: bool,
    ) -> Rc<[String]> {
        if let Some(hit) =
            self.extra_facts_cache
                .borrow_mut()
                .get(id, recency_ms, self.now_ms, has_full)
        {
            return hit;
        }
        let facts: Rc<[String]> = Rc::from(shelf_core::preview_extra_facts(
            details,
            full_text,
            self.now_ms,
        ));
        self.extra_facts_cache.borrow_mut().insert(
            id,
            recency_ms,
            self.now_ms,
            has_full,
            Rc::clone(&facts),
        );
        facts
    }

    pub(crate) fn toggle_settings(&mut self, tx: &mut Tx) {
        self.settings_open = !self.settings_open;
        self.close_preview();
        if self.settings_open {
            self.last_status_refresh_ms
                .set(Some(self.clock.now_unix_ms()));
            self.pending_status_refresh.set(false);
            self.send(WorkerCommand::RefreshStatus);
            tx.focus("open-at-login", false);
        } else {
            self.cancel_retention_preview();
            tx.focus("search-input", false);
        }
    }

    pub(crate) fn toggle_login_item(&mut self, _tx: &mut Tx) {
        let next = !self.login_item_enabled;
        #[cfg(target_os = "linux")]
        let done = shelf_platform::linux::app::start_at_login(next);
        #[cfg(not(target_os = "linux"))]
        let done = rune::login_item::set_enabled(next).is_ok();
        if done {
            self.login_item_enabled = next;
        }
    }

    // Keys.

    /// Handles window-level keyboard shortcuts before they hit the search text field.
    pub(crate) fn handle_key_capture(&mut self, ev: &KeyEvent, tx: &mut Tx) -> bool {
        self.now_doing("a key");
        // Super belongs to the desktop.
        if cfg!(target_os = "linux") && ev.mods.logo {
            return true;
        }
        // On X11 the letter of the shortcut that opened the shelf repeats here while it is held.
        if self.commands.is_letter_from_before() {
            self.commands.see(self.desktop.key_moves());
            if self.commands.is_letter_from_before() {
                return true;
            }
        }
        if self.on_menu_key(ev, tx) {
            return true;
        }
        if ev.key == Key::Escape {
            if !tx.key_repeat() {
                self.step_back(tx);
            }
            return true;
        }
        if ev.is_command(',') {
            self.toggle_settings(tx);
            return true;
        }
        if ev.is_command('\\') {
            self.cycle_view_mode(tx);
            return true;
        }
        // Settings and the buttons in the bar use the ordinary keys: Tab, Space and Return.
        let answers_wanted = self.notice.as_ref().is_some_and(|n| n.action().is_some())
            || (self.notice.is_none() && !self.pairing.is_empty());
        let on_a_button = tx.focused().is_some_and(|key| key != "search-input");
        if self.settings_open || (answers_wanted && (on_a_button || ev.key == Key::Tab)) {
            return false;
        }
        let plain_key = !ev.mods.cmd && !ev.mods.alt && !ev.mods.shift && !ev.mods.ctrl;
        // With text in the box, a modifier still moves the text caret.
        let moves = plain_key || self.search_edit.text.is_empty();
        let page = isize::try_from(self.on_screen.len().saturating_sub(2)).unwrap_or(1);
        let is_repeat = tx.key_repeat();
        match ev.key {
            Key::Command('c') if !ev.mods.shift => {
                // Selected text wins, in the search box and in the preview.
                let in_box = tx.text_focused() && !self.search_edit.selected().is_empty();
                let in_preview = tx.text_selection().is_some_and(|t| !t.text().is_empty());
                return !(in_box || in_preview) && self.press(Act::Copy, Pointer::Ring, tx);
            }
            Key::ContextMenu => return self.press(Act::OpenMenu, Pointer::Ring, tx),
            Key::Function(10) if ev.mods.shift => {
                return self.press(Act::OpenMenu, Pointer::Ring, tx);
            }
            Key::Enter => {
                let plain = ev.mods.shift;
                self.press(Act::Paste { plain }, Pointer::Ring, tx);
            }
            Key::Home if moves => self.move_selection_with_repeat(isize::MIN, is_repeat, tx),
            Key::Left if moves && ev.mods.cmd => {
                self.move_selection_with_repeat(isize::MIN, is_repeat, tx);
            }
            Key::End if moves => {
                self.cancel_hold_settle(tx);
                self.select_last(tx);
            }
            Key::Right if moves && ev.mods.cmd => {
                self.cancel_hold_settle(tx);
                self.select_last(tx);
            }
            Key::Left | Key::Up if moves => self.move_selection_with_repeat(-1, is_repeat, tx),
            Key::Right | Key::Down if moves => self.move_selection_with_repeat(1, is_repeat, tx),
            Key::PageUp => self.move_selection_with_repeat(-page.max(1), is_repeat, tx),
            Key::PageDown => self.move_selection_with_repeat(page.max(1), is_repeat, tx),
            Key::Tab => {
                self.dispatch_filter(
                    FilterEvent::StepKind {
                        forward: !ev.mods.shift,
                        saved_count: self.saved_count,
                    },
                    tx,
                );
            }
            Key::Backspace if ev.mods.cmd => {
                // As in any text field, ⌘⌫ clears an active search. ⌘⇧⌫, or ⌘⌫ on an empty
                // search, deletes the selected clip.
                if ev.mods.shift || self.search_edit.text.is_empty() {
                    self.press(Act::Delete, Pointer::Ring, tx);
                } else {
                    self.clear_search(tx);
                }
            }
            // Only without Shift: ⌘⇧3, ⌘⇧4 and ⌘⇧5 take screenshots on a Mac.
            Key::Command(digit @ '1'..='9') if !ev.mods.shift => {
                let at = digit as usize - '1' as usize;
                self.press(Act::Paste { plain: false }, Pointer::Number(at), tx);
            }
            Key::Command('s') => {
                self.press(Act::ToggleStar, Pointer::Ring, tx);
            }
            Key::Command('o') if !ev.mods.shift => {
                return self.press(Act::OpenPage, Pointer::Ring, tx);
            }
            Key::Command('z') if !ev.mods.shift => return self.undo_delete(tx),
            Key::Text(ref t)
                if t == " "
                    && !ev.mods.cmd
                    && (self.search_edit.text.is_empty() || self.preview_open) =>
            {
                self.cancel_hold_settle(tx);
                self.toggle_preview();
            }
            _ => return false,
        }
        true
    }

    /// Escape undoes one thing at a time: preview, settings, search, scopes, kind, then the panel.
    fn step_back(&mut self, tx: &mut Tx) {
        self.waiting.retain(|(act, _)| !act.is_for_now());
        if self.preview_open {
            self.close_preview();
        } else if self.settings_open {
            self.toggle_settings(tx);
        } else if self.dispatch_filter(FilterEvent::StepBackEsc, tx) == EscStep::ClosePanel {
            self.hide_shelf(tx);
        }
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

    /// Formats the static 1-line status cue for the first active `shelf wait` subscriber.
    /// Avoids a stale frozen elapsed counter when the panel is idle (zero timer ticks).
    #[must_use]
    pub(crate) fn active_waiter_line(&self) -> Option<String> {
        let first = self.active_waiters.first()?;
        let raw_agent = first.agent.as_deref().unwrap_or("Agent");
        let agent = crate::model::sanitize_label(raw_agent);
        let label = first
            .label
            .as_deref()
            .map(crate::model::sanitize_label)
            .filter(|l| !l.is_empty());
        let who = match label {
            Some(l) => format!("{agent} ({l})"),
            None => agent,
        };
        if self.active_waiters.len() > 1 {
            Some(format!("{who} +{} waiting", self.active_waiters.len() - 1))
        } else {
            Some(format!("{who} waiting"))
        }
    }

    pub(crate) fn update_agent_policy(&mut self, edit: impl FnOnce(&mut AgentPolicy)) {
        edit(&mut self.agent_policy);
        self.send(WorkerCommand::UpdateAgentPolicy(self.agent_policy.clone()));
    }

    pub(crate) fn toggle_site_icons(&mut self, _tx: &mut Tx) {
        self.show_site_icons = !self.show_site_icons;
        self.send(WorkerCommand::ShowSiteIcons(self.show_site_icons));
        self.look_again();
    }

    fn cancel_retention_preview(&mut self) {
        self.pending_retention_confirm = None;
        self.retention_preview_gen = self.retention_preview_gen.wrapping_add(1);
    }

    pub(crate) fn request_history_retention(&mut self, retention: HistoryRetention, _tx: &mut Tx) {
        if retention == self.history_retention {
            self.cancel_retention_preview();
            return;
        }
        self.pending_retention_confirm = None;
        self.retention_preview_gen = self.retention_preview_gen.wrapping_add(1);
        self.send(WorkerCommand::PreviewRetention {
            retention,
            generation: self.retention_preview_gen,
        });
    }

    pub(crate) fn confirm_history_retention(&mut self, _tx: &mut Tx) {
        let Some((retention, _)) = self.pending_retention_confirm.take() else {
            return;
        };
        self.retention_preview_gen = self.retention_preview_gen.wrapping_add(1);
        self.history_retention = retention;
        self.retention_gen = self.retention_gen.wrapping_add(1);
        self.send(WorkerCommand::ApplyRetention {
            retention,
            generation: self.retention_gen,
            confirmed: true,
            preview_gen: self.retention_preview_gen,
        });
    }

    pub(crate) fn cancel_history_retention(&mut self, _tx: &mut Tx) {
        self.cancel_retention_preview();
    }

    pub(crate) fn toggle_sense_ocr(&mut self, _tx: &mut Tx) {
        self.sense_ocr_enabled = !self.sense_ocr_enabled;
        self.sense_ocr_gen = self.sense_ocr_gen.wrapping_add(1);
        self.send(WorkerCommand::SetSenseOcrEnabled {
            enabled: self.sense_ocr_enabled,
            generation: self.sense_ocr_gen,
        });
    }

    pub(crate) fn toggle_sense_meaning_search(&mut self, _tx: &mut Tx) {
        self.sense_meaning_search = !self.sense_meaning_search;
        self.sense_meaning_gen = self.sense_meaning_gen.wrapping_add(1);
        if !self.sense_meaning_search {
            self.reset_meaning_results();
        }
        self.send(WorkerCommand::SetSenseMeaningSearch {
            enabled: self.sense_meaning_search,
            generation: self.sense_meaning_gen,
        });
    }

    pub(crate) fn clear_vector_index(&mut self, _tx: &mut Tx) {
        self.vectors_indexed = 0;
        self.reset_meaning_results();
        self.send(WorkerCommand::ClearVectorIndex);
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
                    self.desired_preview_pane_height(card, 1.0)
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
