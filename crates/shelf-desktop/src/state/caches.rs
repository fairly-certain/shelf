//! Bounded in-memory caches and idle memory trimming for [`ShelfState`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use rune::{Image, Span, TextEdit, Tx, WakeKey};
use shelf_platform::ClipboardRepresentation;
use shelf_protocol::{ClipTrailSummary, ItemId};

use crate::filters::FilterEvent;
use crate::model::{CardItem, SharedSpans, merged_highlight_spans};
use crate::theme::{Look, PREVIEW_WRAP_CHARS, format_age};
use crate::worker::WorkerCommand;

use super::{FIRST_SCREEN, REOPEN_RESET_AFTER_MS, ShelfState, ViewMode};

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
/// Multi-slot speculative paste payload LRU limits.
const PREFETCH_CACHE_CAP: usize = 8;
const PREFETCH_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;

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
pub(super) struct PrefetchCache {
    /// Most-recently-used entries sit at the back.
    entries: VecDeque<(ItemId, Vec<Vec<ClipboardRepresentation>>, usize)>,
    total_bytes: usize,
}

impl PrefetchCache {
    pub(super) fn contains(&self, id: ItemId) -> bool {
        self.entries.iter().any(|(entry_id, _, _)| *entry_id == id)
    }

    pub(super) fn get_cloned(&mut self, id: ItemId) -> Option<Vec<Vec<ClipboardRepresentation>>> {
        let pos = self
            .entries
            .iter()
            .position(|(entry_id, _, _)| *entry_id == id)?;
        let entry = self.entries.remove(pos)?;
        let cloned = entry.1.clone();
        self.entries.push_back(entry);
        Some(cloned)
    }

    pub(super) fn insert(&mut self, id: ItemId, items: Vec<Vec<ClipboardRepresentation>>) {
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

    pub(super) fn clear(&mut self) {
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
pub(super) struct CardCache {
    map: HashMap<ItemId, Rc<CardItem>>,
    order: VecDeque<ItemId>,
}

impl CardCache {
    pub(super) fn get(&mut self, id: ItemId) -> Option<Rc<CardItem>> {
        let card = self.map.get(&id).cloned()?;
        if let Some(pos) = self.order.iter().position(|&k| k == id) {
            self.order.remove(pos);
            self.order.push_back(id);
        }
        Some(card)
    }

    pub(super) fn insert(&mut self, card: Rc<CardItem>) {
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
pub(super) struct PlacedPanel {
    is_notice: bool,
    view_mode: ViewMode,
    x_bits: u32,
    y_bits: u32,
    w_bits: u32,
    h_bits: u32,
    scale_bits: u32,
}

impl PlacedPanel {
    pub(super) const fn new(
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
pub(super) fn count_visual_lines(text: &str) -> usize {
    text.lines()
        .map(|l| l.chars().count().div_ceil(PREVIEW_WRAP_CHARS).max(1))
        .sum()
}

/// Cached full preview payload (both themes' syntax spans share one entry).
#[derive(Clone, Default)]
pub(super) struct CachedPreview {
    pub(super) text: Option<Rc<str>>,
    pub(super) spans: Option<SharedSpans>,
    pub(super) image: Option<Image>,
    pub(super) trail: Option<ClipTrailSummary>,
    pub(super) staleness: Option<String>,
    pub(super) visual_lines: Option<usize>,
}

impl CachedPreview {
    const fn is_complete(&self) -> bool {
        self.trail.is_some() && (self.text.is_some() || self.image.is_some())
    }
}

/// Bounded 16-entry LRU cache of preview payloads keyed logically by `(ItemId, recency_ms)`.
#[derive(Default)]
pub(super) struct PreviewCache {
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

    pub(super) fn upsert(&mut self, id: ItemId, recency_ms: u64) -> &mut CachedPreview {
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
pub(super) struct SpanCache {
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
pub(super) struct CardRenderCache {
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

    pub(super) fn remove_id(&mut self, id: ItemId) {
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
pub(super) struct ExtraFactsCache {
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

impl ShelfState {
    /// Releases decoded textures, transient caches, GPU budget and SQLite scratch pages after
    /// the panel has remained hidden past [`super::IDLE_EVICT_AFTER_MS`].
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

    #[cfg(test)]
    pub(crate) fn card_cache_contains(&self, id: ItemId) -> bool {
        self.card_cache.map.contains_key(&id)
    }

    #[cfg(test)]
    pub(crate) fn card_cache_len(&self) -> usize {
        self.card_cache.map.len()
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

    pub(super) fn invalidate_item_render_and_preview(&mut self, id: ItemId) {
        self.card_cache.remove(id);
        self.preview_cache.remove_id(id);
        self.span_cache.borrow_mut().remove_id(id);
        self.card_render_cache.borrow_mut().remove_id(id);
        self.extra_facts_cache.borrow_mut().remove_id(id);
    }

    pub(super) fn invalidate_item_caches(&mut self, id: ItemId) {
        self.invalidate_item_render_and_preview(id);
        self.prefetched.remove(id);
        self.prefetch_in_flight.remove(&id);
    }

    pub(super) fn clear_derived_caches(&mut self) {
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

    pub(super) fn restore_preview_from_cache(&mut self, id: ItemId) -> bool {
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

    pub(super) fn schedule_hold_settle(&mut self, tx: &mut Tx) {
        self.hold_settle_at_ms = Some(self.clock.now_unix_ms().saturating_add(HOLD_SETTLE_MS));
        tx.wake_after_key(HOLD_SETTLE_WAKE_KEY, Duration::from_millis(HOLD_SETTLE_MS));
    }

    pub(super) fn cancel_hold_settle(&mut self, tx: &mut Tx) {
        if self.hold_settle_at_ms.take().is_some() {
            tx.cancel_wake(HOLD_SETTLE_WAKE_KEY);
        }
    }

    pub(super) fn flush_hold_settle(&mut self) -> bool {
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
}
