//! Search query dispatch, `MemIndex` pagination, facets, and semantic meaning search.

use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;

use rune::{TextEdit, Tx};
use shelf_core::{LocalTime, ParsedQuery, QueryTerm};
use shelf_protocol::{ContentHash, ItemId};
use shelf_store::{SearchCursor, SearchOptions};

use crate::filters::{EscStep, FilterEvent};
use crate::list::PAGE;
use crate::model::{CardItem, Row};
use crate::theme::{CARD_READING_WIDTH, CardWidth};
use crate::timings::Wait;
use crate::worker::{Reading, Search, Timer, WorkerCommand};

use super::{PendingMeaningQuery, Readings, ShelfState};

/// Debounce window before sending a semantic `MeaningSearch` request to `sense.sock`.
const MEANING_DEBOUNCE_MS: u64 = 150;
/// Minimum trimmed query length (in chars) for meaning search and miss-audition tracking.
pub(super) const MIN_MEANING_QUERY_CHARS: usize = 3;
/// Maximum number of semantic hits appended below exact matches.
const MEANING_RESULT_LIMIT: usize = 8;
/// Window after closing Shelf without picking within which re-copying an older clip logs a miss.
const SEARCH_MISS_WINDOW_MS: u64 = 10 * 60 * 1_000;
/// How long cards stay in view before anyone can be said to be looking at them.
const LOOK_MS: u64 = 400;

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

pub(super) fn looks_like_secret_query(query: &str) -> bool {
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

impl ShelfState {
    // Finding clips.

    pub(super) fn on_results(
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
                    tx.scroll_to_instant(self.list_scroll_key(), 0.0, 0.0);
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
    pub(super) fn settle_window(&mut self) {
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
    pub(super) fn look_again(&mut self) {
        self.views += 1;
        if self.is_open() && self.show_site_icons {
            self.start_timer(Timer::LookedAt(self.views), LOOK_MS);
        }
    }

    pub(super) fn want_site_icons(&self) {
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

    pub(super) fn load_pictures(&mut self) {
        let near = self.on_screen.start.saturating_sub(2)..self.on_screen.end.saturating_add(4);
        let (thumbs, icons) = self.pictures_in(near);
        let thumbs = self.thumbs.want(thumbs);
        let icons = self.icons.want(icons);
        if !(thumbs.is_empty() && icons.is_empty()) {
            self.send(WorkerCommand::LoadPictures { thumbs, icons });
        }
    }

    pub(super) fn pictures_in(
        &self,
        places: Range<usize>,
    ) -> (HashSet<ContentHash>, HashSet<ContentHash>) {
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

    /// Advances the logical viewport window and pagination lookahead around `index` when the
    /// list widget is replaced by a preview pane (such as in Stack mode).
    pub(super) fn prefetch_around_index(&mut self, index: usize) {
        let span = self.on_screen.len().max(1);
        let half = span / 2;
        let max_start = self.list.len().saturating_sub(span);
        let start = index.saturating_sub(half).min(max_start);
        let end = start.saturating_add(span).min(self.list.len());
        let next_range = start..end;
        let has_more = self.list.next_page().is_some() || self.mem_next_offset.is_some();
        let needs_more = has_more && index.saturating_add(PAGE / 2) >= self.list.len();
        if self.on_screen != next_range || needs_more {
            self.on_screen = next_range;
            self.settle_window();
        }
    }

    pub(super) fn load_more(&mut self, how_many: usize) {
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

    pub(super) fn current_search(&self) -> Search {
        Search(self.filters.clone())
    }

    pub(super) fn parse_local_search(&self, search: &Search) -> shelf_core::ParsedQuery {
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
    pub(super) fn refresh(&mut self) {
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

    pub(super) fn change(&mut self, cmd: WorkerCommand) {
        self.order_changed = true;
        self.send(cmd);
        self.read_afresh();
    }

    /// Reads what is on screen again and ignores answers to readings taken before now, so a clip
    /// just deleted, restored, starred or fetched never flickers back.
    pub(super) fn read_afresh(&mut self) {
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
            tx.scroll_to_instant(self.list_scroll_key(), 0.0, 0.0);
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
            tx.scroll_to_instant(self.list_scroll_key(), 0.0, 0.0);
            self.timings.start(Wait::Search);
            self.start_search();
        }
        transition.esc.unwrap_or(EscStep::Handled)
    }

    /// Clears the search box while keeping any active filter tabs or scope pills.
    pub(crate) fn clear_search(&mut self, tx: &mut Tx) {
        self.dispatch_filter(FilterEvent::ClearText, tx);
    }

    pub(super) fn reset_meaning_results(&mut self) {
        self.meaning_gen = self.meaning_gen.wrapping_add(1);
        self.pending_meaning_query = None;
        self.meaning_hits.clear();
        self.list.clear_meaning_cards();
    }

    pub(super) fn schedule_meaning_search(&mut self, parsed: &ParsedQuery) {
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

    pub(super) fn dispatch_meaning_search(&self, pending: PendingMeaningQuery) {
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

    pub(super) fn on_meaning_results(&mut self, generation: u64, cards: Vec<CardItem>) -> bool {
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

    pub(super) fn check_search_miss_on_capture(&mut self, id: ItemId, created_at_ms: u64) {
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

    /// Restores facet metadata from `MemIndex` after idle cache eviction without
    /// replacing `self.list` or disturbing the user's preserved scroll position.
    pub(super) fn refresh_facets_from_mem_index(&mut self) {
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
}
