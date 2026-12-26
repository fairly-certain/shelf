//! The clips on the strip: which are loaded, which one is selected, and how new results are taken
//! in without moving anything the person is looking at.
//!
//! Selection is an [`ItemId`]. A slot's place is fixed from the moment it is first listed until the
//! next search or open, so a clip that is starred or copied again stays where it was.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use shelf_protocol::{ContentHash, ItemId};
use shelf_store::SearchCursor;

use crate::model::{CardItem, CodeSpans, Row, SharedSpans};
use crate::theme::CardWidth;

/// Clips asked for at a time.
pub(crate) const PAGE: usize = 60;
/// Cards kept in full on each side of the ones on screen. Slots further away keep only their ID,
/// time and width, so scrolling through all of history costs about 40 bytes a clip.
const KEEP_AROUND: usize = 90;

/// One place on the strip.
#[derive(Debug, Clone)]
pub(crate) struct Slot {
    pub(crate) id: ItemId,
    /// The clip's time when it was first listed. Decides where new arrivals go.
    pub(crate) recency_ms: u64,
    pub(crate) width: CardWidth,
    pub(crate) card: Option<Rc<CardItem>>,
    pub(crate) spans: Option<SharedSpans>,
}

impl Slot {
    fn from_row(row: Row) -> Self {
        let mut slot = Self {
            id: row.id,
            recency_ms: row.recency_ms,
            width: row.width,
            card: None,
            spans: None,
        };
        if let Some(card) = row.card {
            slot.adopt(*card);
        }
        slot
    }

    /// Takes `card` unless it is what the slot already shows. Returns whether anything changed.
    fn adopt(&mut self, card: CardItem) -> bool {
        let mut recency_changed = false;
        if self.recency_ms == 0 || card.recency_ms > self.recency_ms {
            self.recency_ms = card.recency_ms;
            recency_changed = true;
        }
        if self.card.as_deref() == Some(&card) {
            return recency_changed;
        }
        self.width = card.width;
        self.spans = card.code.as_ref().map(CodeSpans::share);
        self.card = Some(Rc::new(card));
        true
    }

    /// Takes a shared `Rc<CardItem>` without cloning when reusing from an in-memory cache.
    fn adopt_rc(&mut self, card: Rc<CardItem>) -> bool {
        let mut recency_changed = false;
        if self.recency_ms == 0 || card.recency_ms > self.recency_ms {
            self.recency_ms = card.recency_ms;
            recency_changed = true;
        }
        if self
            .card
            .as_ref()
            .is_some_and(|cur| Rc::ptr_eq(cur, &card) || cur == &card)
        {
            return recency_changed;
        }
        self.width = card.width;
        self.spans = card.code.as_ref().map(CodeSpans::share);
        self.card = Some(card);
        true
    }
}

/// Everything found so far for the current search, newest first.
#[derive(Debug, Default)]
pub(crate) struct ResultList {
    slots: Vec<Slot>,
    /// `O(1)` lookup from [`ItemId`] to index in `slots`.
    positions: HashMap<ItemId, usize>,
    selected: Option<ItemId>,
    /// Where the selection was when its clip disappeared, so an arrow key carries on from there.
    resume_at: usize,
    /// Where the next page starts. `None` once the last clip has been loaded.
    next: Option<SearchCursor>,
    /// Kept through a refresh even when the store no longer lists them (unstarred under "Saved").
    held: HashSet<ItemId>,
    /// Index where appended meaning-search hits begin (exact hits sit at `0..divider`).
    meaning_divider: Option<usize>,
    /// Changes when an ID or its place changes. Lets the strip skip rereading 23,000 keys.
    order_version: u64,
}

impl ResultList {
    pub(crate) fn slots(&self) -> &[Slot] {
        &self.slots
    }

    pub(crate) const fn len(&self) -> usize {
        self.slots.len()
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub(crate) const fn next_page(&self) -> Option<SearchCursor> {
        self.next
    }

    pub(crate) const fn order_version(&self) -> u64 {
        self.order_version
    }

    pub(crate) const fn meaning_divider(&self) -> Option<usize> {
        self.meaning_divider
    }

    pub(crate) fn exact_len(&self) -> usize {
        self.meaning_divider
            .map_or(self.slots.len(), |d| d.min(self.slots.len()))
    }

    pub(crate) const fn selected(&self) -> Option<ItemId> {
        self.selected
    }

    pub(crate) fn position(&self, id: ItemId) -> Option<usize> {
        self.positions.get(&id).copied()
    }

    pub(crate) fn contains(&self, id: ItemId) -> bool {
        self.positions.contains_key(&id)
    }

    pub(crate) fn selected_index(&self) -> Option<usize> {
        self.selected.and_then(|id| self.position(id))
    }

    pub(crate) fn card(&self, id: ItemId) -> Option<&Rc<CardItem>> {
        let at = self.position(id)?;
        self.slots.get(at)?.card.as_ref()
    }

    /// Whether `id` is listed without its card.
    pub(crate) fn lacks_card(&self, id: ItemId) -> bool {
        self.position(id)
            .and_then(|at| self.slots.get(at))
            .is_some_and(|s| s.card.is_none())
    }

    pub(crate) fn selected_card(&self) -> Option<&Rc<CardItem>> {
        self.selected.and_then(|id| self.card(id))
    }

    /// Changes a loaded card in place.
    pub(crate) fn edit_card(&mut self, id: ItemId, edit: impl FnOnce(&mut CardItem)) {
        if let Some(at) = self.position(id)
            && let Some(card) = self.slots.get_mut(at).and_then(|s| s.card.as_mut())
        {
            edit(Rc::make_mut(card));
        }
    }

    /// Fills in cards already cached as `Rc<CardItem>` without cloning.
    pub(crate) fn adopt_shared_cards(&mut self, cards: impl IntoIterator<Item = Rc<CardItem>>) {
        for card in cards {
            if let Some(at) = self.position(card.id)
                && let Some(slot) = self.slots.get_mut(at)
            {
                slot.adopt_rc(card);
            }
        }
    }

    fn rebuild_positions(&mut self) {
        self.positions.clear();
        self.positions.reserve(self.slots.len());
        for (idx, slot) in self.slots.iter().enumerate() {
            self.positions.insert(slot.id, idx);
        }
    }

    /// Puts a site's icon on every loaded card from there.
    pub(crate) fn set_site_icon(&mut self, site: &str, icon: ContentHash) {
        let cards = self.slots.iter_mut().filter_map(|s| s.card.as_mut());
        for card in cards {
            if card.page.as_ref().is_some_and(|page| page.site == site)
                && let Some(page) = &mut Rc::make_mut(card).page
            {
                page.icon = Some(icon);
            }
        }
    }

    pub(crate) fn hold(&mut self, id: ItemId) {
        self.held.insert(id);
    }

    /// Selects `id` if it is listed.
    pub(crate) fn select(&mut self, id: ItemId) -> bool {
        let Some(at) = self.position(id) else {
            return false;
        };
        self.selected = Some(id);
        self.resume_at = at;
        true
    }

    pub(crate) fn select_index(&mut self, at: usize) -> Option<ItemId> {
        let id = self.slots.get(at)?.id;
        self.selected = Some(id);
        self.resume_at = at;
        Some(id)
    }

    pub(crate) fn select_first(&mut self) {
        self.selected = None;
        self.resume_at = 0;
        self.select_index(0);
    }

    /// Moves the selection by `delta` places, stopping at the ends. Returns the clip now selected
    /// if it changed.
    pub(crate) fn step(&mut self, delta: isize) -> Option<ItemId> {
        let last = self.slots.len().checked_sub(1)?;
        let next = match self.selected_index() {
            Some(at) => at.saturating_add_signed(delta).min(last),
            // The selected clip went away. Its old place now holds what followed it.
            None if delta > 0 => (self.resume_at + delta.unsigned_abs() - 1).min(last),
            None => self.resume_at.saturating_add_signed(delta).min(last),
        };
        let before = self.selected;
        let now = self.select_index(next);
        (now != before).then_some(now).flatten()
    }

    /// Starts over with the results of a new search.
    pub(crate) fn replace(&mut self, rows: Vec<Row>, next: Option<SearchCursor>) {
        let at = self.selected_index();
        let mut old: HashMap<ItemId, Slot> = self.slots.drain(..).map(|s| (s.id, s)).collect();
        self.slots = rows
            .into_iter()
            .map(|row| match old.remove(&row.id) {
                Some(mut slot) => {
                    if row.recency_ms > slot.recency_ms {
                        slot.recency_ms = row.recency_ms;
                        // Recency advanced (clip was re-copied): drop stale cached card copy so
                        // `settle_window()` reloads its updated timestamp/copied summary.
                        slot.card = None;
                        slot.spans = None;
                    }
                    if let Some(card) = row.card {
                        slot.adopt(*card);
                    }
                    slot
                }
                None => Slot::from_row(row),
            })
            .collect();
        self.next = next;
        self.held.clear();
        self.meaning_divider = None;
        self.rebuild_positions();
        self.order_version += 1;
        self.forget_missing_selection(at);
    }

    /// Removes any appended meaning-search slots while preserving exact results and selection.
    pub(crate) fn clear_meaning_cards(&mut self) {
        let Some(div) = self.meaning_divider.take() else {
            return;
        };
        let at = self.selected_index();
        self.slots.truncate(div);
        self.rebuild_positions();
        self.order_version += 1;
        if at.is_some_and(|idx| idx >= div) {
            self.selected = None;
            self.resume_at = div;
        }
    }

    /// Replaces any appended meaning-search slots with deduplicated `cards` below exact matches.
    ///
    /// Never moves selection when exact results already exist and one is selected. When exact
    /// results are empty (`0` exact hits), selects the first meaning hit so Return / ⌘C work
    /// immediately. Returns the kept deduplicated cards in display order.
    pub(crate) fn set_meaning_cards(&mut self, cards: Vec<CardItem>) -> Vec<CardItem> {
        let had_meaning = self.meaning_divider.take();
        let prev_sel_idx = self.selected_index();
        if let Some(div) = had_meaning {
            self.slots.truncate(div);
            self.rebuild_positions();
            if prev_sel_idx.is_some_and(|idx| idx >= div) {
                self.selected = None;
                self.resume_at = div;
            }
        }
        let exact_end = self.slots.len();
        let mut kept = Vec::new();
        let mut seen = HashSet::with_capacity(cards.len());
        for card in cards {
            if self.positions.contains_key(&card.id) || !seen.insert(card.id) {
                continue;
            }
            let slot = Slot {
                id: card.id,
                recency_ms: card.recency_ms,
                width: card.width,
                spans: card.code.as_ref().map(CodeSpans::share),
                card: Some(Rc::new(card.clone())),
            };
            let idx = self.slots.len();
            self.positions.insert(slot.id, idx);
            self.slots.push(slot);
            kept.push(card);
        }
        if !kept.is_empty() {
            self.meaning_divider = Some(exact_end);
            self.order_version += 1;
            if exact_end == 0 && self.selected.is_none() {
                self.select_index(0);
            }
        } else if had_meaning.is_some() {
            self.order_version += 1;
        }
        kept
    }

    fn detach_meaning(&mut self) -> Vec<Slot> {
        let Some(div) = self.meaning_divider.take() else {
            return Vec::new();
        };
        let saved = self.slots.split_off(div);
        self.rebuild_positions();
        saved
    }

    fn reattach_meaning(&mut self, saved: Vec<Slot>, prev_selected: Option<ItemId>) {
        if saved.is_empty() {
            return;
        }
        let exact_end = self.slots.len();
        let mut added = false;
        for slot in saved {
            if !self.positions.contains_key(&slot.id) {
                let idx = self.slots.len();
                self.positions.insert(slot.id, idx);
                self.slots.push(slot);
                added = true;
            }
        }
        if added {
            self.meaning_divider = Some(exact_end);
            self.order_version += 1;
        }
        if self.selected.is_none()
            && let Some(id) = prev_selected
            && self.positions.contains_key(&id)
        {
            self.selected = Some(id);
        }
    }

    /// Takes in a fresh reading of the newest part of the same search. Clips already listed keep
    /// their places, new ones go where their time puts them, and ones that are gone leave. Clips
    /// older than the reading reaches stay as they are.
    ///
    /// Returns `false` if more arrived than the reading holds, which leaves some out.
    pub(crate) fn refresh(&mut self, rows: Vec<Row>, next: Option<SearchCursor>) -> bool {
        let prev_selected = self.selected;
        let saved_meaning = self.detach_meaning();
        let at = self.selected_index();
        let asked = rows.len();
        let mut fresh: HashMap<ItemId, Row> = HashMap::with_capacity(asked);
        let mut order = Vec::with_capacity(asked);
        // How far back the reading goes.
        let reach = rows.last().map_or(u64::MAX, |r| r.recency_ms);
        for row in rows {
            order.push(row.id);
            fresh.insert(row.id, row);
        }
        let arrivals: Vec<ItemId> = order
            .into_iter()
            .filter(|id| !self.positions.contains_key(id))
            .collect();
        let reaches_end = next.is_none();
        let is_whole = reaches_end || arrivals.len() < asked;
        let reads_past_all = reaches_end || self.slots.last().is_none_or(|s| s.recency_ms >= reach);

        let before = self.slots.len();
        let held = &self.held;
        self.slots.retain_mut(|slot| match fresh.remove(&slot.id) {
            Some(row) => {
                if let Some(card) = row.card {
                    slot.adopt(*card);
                }
                true
            }
            None => (!reaches_end && slot.recency_ms <= reach) || held.contains(&slot.id),
        });
        let removed = before != self.slots.len();

        for id in &arrivals {
            if let Some(row) = fresh.remove(id) {
                self.insert(Slot::from_row(row));
            }
        }
        if reads_past_all {
            self.next = next;
        }
        if removed || !arrivals.is_empty() {
            self.rebuild_positions();
            self.order_version += 1;
        }
        self.reattach_meaning(saved_meaning, prev_selected);
        self.forget_missing_selection(at);
        is_whole
    }

    /// Takes clips off that are gone from the history.
    pub(crate) fn drop_gone(&mut self, gone: &[ItemId]) {
        if gone.is_empty() {
            return;
        }
        let at = self.selected_index();
        let mut div = self.meaning_divider;
        let mut idx = 0usize;
        self.slots.retain(|s| {
            let keep = !gone.contains(&s.id);
            if !keep
                && let Some(d) = div.as_mut()
                && idx < *d
            {
                *d -= 1;
            }
            idx += 1;
            keep
        });
        if div.is_some_and(|d| d >= self.slots.len()) {
            div = None;
        }
        self.meaning_divider = div;
        self.rebuild_positions();
        self.order_version += 1;
        self.forget_missing_selection(at);
    }

    /// Adds the next page.
    pub(crate) fn append(&mut self, rows: Vec<Row>, next: Option<SearchCursor>) {
        let prev_selected = self.selected;
        let saved_meaning = self.detach_meaning();
        let mut seen: HashSet<ItemId> = HashSet::with_capacity(rows.len());
        for row in rows {
            if !self.positions.contains_key(&row.id) && seen.insert(row.id) {
                let idx = self.slots.len();
                self.positions.insert(row.id, idx);
                self.slots.push(Slot::from_row(row));
            }
        }
        self.next = next;
        self.reattach_meaning(saved_meaning, prev_selected);
    }

    /// Takes `id` off the strip and selects what moved into its place.
    pub(crate) fn remove(&mut self, id: ItemId) -> Option<Slot> {
        let at = self.position(id)?;
        let slot = self.slots.remove(at);
        if let Some(div) = self.meaning_divider.as_mut() {
            if at < *div {
                *div -= 1;
            }
            if *div >= self.slots.len() {
                self.meaning_divider = None;
            }
        }
        self.rebuild_positions();
        self.order_version += 1;
        if self.selected == Some(id) {
            self.selected = None;
            self.select_index(at.min(self.slots.len().saturating_sub(1)));
        }
        Some(slot)
    }

    /// Puts a slot where its time says it belongs, deduplicating against any trailing meaning hits.
    pub(crate) fn insert(&mut self, slot: Slot) {
        let exact_end = self.exact_len();
        if let Some(rel) = self.slots[exact_end..].iter().position(|s| s.id == slot.id) {
            self.slots.remove(exact_end + rel);
            if self
                .meaning_divider
                .is_some_and(|div| div >= self.slots.len())
            {
                self.meaning_divider = None;
            }
        }
        let exact_end = self.exact_len();
        let at = self.slots[..exact_end]
            .iter()
            .position(|s| s.recency_ms <= slot.recency_ms)
            .unwrap_or(exact_end);
        self.slots.insert(at, slot);
        if let Some(div) = self.meaning_divider.as_mut() {
            *div += 1;
        }
        self.rebuild_positions();
        self.order_version += 1;
    }

    /// Keeps only the first page, for when the panel is put away.
    pub(crate) fn rewind(&mut self) {
        self.meaning_divider = None;
        if self.slots.len() > PAGE {
            self.slots.truncate(PAGE);
            self.slots.shrink_to_fit();
            self.rebuild_positions();
            self.order_version += 1;
        }
        self.select_first();
    }

    /// The slots worth holding in full when `visible` is on screen.
    pub(crate) fn window(&self, visible: &Range<usize>) -> Range<usize> {
        let end = visible
            .end
            .saturating_add(KEEP_AROUND)
            .min(self.slots.len());
        visible.start.saturating_sub(KEEP_AROUND).min(end)..end
    }

    /// Lets go of cards outside `window` and lists the ones inside it that need loading again.
    pub(crate) fn trim_to(&mut self, window: &Range<usize>) -> Vec<ItemId> {
        let selected = self.selected;
        for (at, slot) in self.slots.iter_mut().enumerate() {
            if !window.contains(&at) && slot.card.is_some() && Some(slot.id) != selected {
                slot.card = None;
                slot.spans = None;
            }
        }
        self.slots
            .get(window.clone())
            .unwrap_or_default()
            .iter()
            .filter(|s| s.card.is_none())
            .map(|s| s.id)
            .collect()
    }

    fn forget_missing_selection(&mut self, at: Option<usize>) {
        if let Some(id) = self.selected
            && !self.contains(id)
        {
            // Selecting whatever slid into its place would let Return paste a clip nobody chose.
            self.selected = None;
            self.resume_at = at.unwrap_or(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Says there is another page. Only a store can make one.
    fn more() -> Option<SearchCursor> {
        use shelf_core::{ParsedQuery, PrivacyPolicy, SystemClock};
        use shelf_store::{
            IngestOptions, RawRepresentation, ShelfStore, StoreConfig, ingest_clipboard_items,
        };
        let dir = tempfile::tempdir().unwrap();
        let device = shelf_protocol::DeviceId::new("local:test");
        let config = StoreConfig::new(dir.path().into());
        let mut store = ShelfStore::open(&config, device.clone()).unwrap();
        for text in ["one", "two"] {
            let rep = RawRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: text.as_bytes().to_vec(),
            };
            ingest_clipboard_items(
                &mut store,
                &[vec![rep]],
                None,
                &PrivacyPolicy::default(),
                &device,
                &SystemClock,
                &IngestOptions::default(),
            )
            .unwrap();
        }
        let next = store.search(&ParsedQuery::default(), 1, 0).unwrap().next;
        assert!(next.is_some());
        next
    }

    fn id(n: u8) -> ItemId {
        ItemId::from_unix_ms(u64::from(n), [n; 10])
    }

    fn row(n: u8) -> Row {
        Row {
            id: id(n),
            recency_ms: u64::from(n),
            width: CardWidth {
                points: 200.0,
                grows: true,
            },
            card: None,
        }
    }

    fn rows(ns: impl IntoIterator<Item = u8>) -> Vec<Row> {
        ns.into_iter().map(row).collect()
    }

    fn ids(list: &ResultList) -> Vec<ItemId> {
        list.slots().iter().map(|s| s.id).collect()
    }

    #[test]
    fn a_clip_that_vanishes_leaves_nothing_selected_and_arrows_resume_from_its_place() {
        let mut list = ResultList::default();
        list.replace(rows([5, 4, 3, 2, 1]), None);
        list.select(id(3));
        list.refresh(rows([5, 4, 2, 1]), None);
        assert_eq!(list.selected(), None);
        assert_eq!(list.step(1), Some(id(2)));

        list.select(id(4));
        list.refresh(rows([5, 2, 1]), None);
        assert_eq!(list.step(-1), Some(id(5)));
    }

    #[test]
    fn a_refresh_keeps_places_and_files_arrivals_by_time() {
        let mut list = ResultList::default();
        list.replace(rows([9, 7, 5, 3]), more());
        // 3 was starred, so the store now lists it first. 8 and 10 are new. 7 is gone.
        let mut fresh = rows([3, 10, 9, 8, 5]);
        fresh[0].recency_ms = 99;
        list.refresh(fresh, more());
        assert_eq!(ids(&list), [10, 9, 8, 5, 3].map(id));
    }

    #[test]
    fn a_reading_of_the_newest_clips_leaves_older_ones_alone() {
        let mut list = ResultList::default();
        list.replace(rows([9, 7, 5, 3, 1]), None);
        // 7 is gone and 10 is new. 3 and 1 are further back than this reading goes.
        list.refresh(rows([10, 9, 5]), more());
        assert_eq!(ids(&list), [10, 9, 5, 3, 1].map(id));
        assert!(list.next_page().is_none(), "the end is still loaded");

        list.replace(rows([5, 3]), more());
        list.refresh(rows([5, 3, 1]), None);
        assert_eq!(ids(&list), [5, 3, 1].map(id));
        assert!(list.next_page().is_none());
    }

    #[test]
    fn pages_overlap_without_repeating_a_clip() {
        let mut list = ResultList::default();
        list.replace(rows([5, 4, 3]), more());
        list.append(rows([3, 2, 1]), None);
        assert_eq!(ids(&list), [5, 4, 3, 2, 1].map(id));
        assert!(list.next_page().is_none());
        for (idx, n) in [5u8, 4, 3, 2, 1].iter().enumerate() {
            assert_eq!(list.position(id(*n)), Some(idx));
        }
        list.remove(id(4));
        assert_eq!(list.position(id(4)), None);
        assert_eq!(list.position(id(3)), Some(1));
        assert_eq!(list.position(id(1)), Some(3));
    }
}
