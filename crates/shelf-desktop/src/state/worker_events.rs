//! Worker event polling, event dispatch, and remote clip fetch reconciliation.

use std::rc::Rc;

use rune::Tx;
use shelf_protocol::{FetchState, ItemId};

use crate::away::Whereabouts;
use crate::model::{CardItem, CodeSpans};
use crate::notice::{Notice, WhyNot};
use crate::qr::{QUIET_MODULES, QrCode, QrLevel};
use crate::theme::Faint;
use crate::worker::{ActivePhonePairing, Purpose, ShelfWorker, Timer, WorkerCommand, WorkerEvent};

use super::caches::count_visual_lines;
use super::{CloseReason, ShelfState, ViewMode, has_failed};

/// A fetch that lands this soon after Return pastes by itself. After that the person has moved on.
const PASTE_ON_ARRIVAL_MS: u64 = 500;

impl ShelfState {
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
        if self.pending_settings_refocus.replace(false)
            && self.settings_open
            && tx.focused().is_none()
        {
            tx.focus(self.settings_page.key(), true);
            changed = true;
        }
        if self.pending_stack_reanchor.replace(false)
            && self.view_mode == ViewMode::Stack
            && !self.settings_open
            && !self.preview_open
            && let Some(id) = self.list.selected()
        {
            tx.scroll_into_view_in("stack-list", id.to_string());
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
            WorkerEvent::PhoneHostsReset {
                refresh_gen,
                targets,
            } => {
                if refresh_gen != self.phone_refresh_gen {
                    return false;
                }
                self.phone_hosts.retain(|h| targets.contains(&h.target));
                if self
                    .phone_selected_target
                    .as_ref()
                    .is_some_and(|sel| !targets.contains(sel))
                {
                    self.phone_selected_target = None;
                }
                if self
                    .phone_pairing
                    .as_ref()
                    .is_some_and(|p| !targets.contains(&p.target))
                {
                    self.phone_pairing = None;
                }
                if self
                    .pending_phone_revoke
                    .as_ref()
                    .is_some_and(|p| !targets.contains(&p.target))
                {
                    self.pending_phone_revoke = None;
                }
                self.phone_pending_targets = targets;
                self.phone_loading = !self.phone_pending_targets.is_empty();
                self.phone_error = None;
                self.auto_select_phone_host();
                true
            }
            WorkerEvent::PhoneHostUpdated { refresh_gen, view } => {
                if refresh_gen != self.phone_refresh_gen {
                    return false;
                }
                let expected = self.phone_pending_targets.contains(&view.target)
                    || self.phone_hosts.iter().any(|h| h.target == view.target);
                if !expected {
                    return false;
                }
                self.phone_pending_targets.retain(|t| t != &view.target);
                self.phone_loading = !self.phone_pending_targets.is_empty();
                if self.pending_phone_revoke.as_ref().is_some_and(|p| {
                    p.target == view.target && !view.tokens.iter().any(|t| t.id == p.token_id)
                }) {
                    self.pending_phone_revoke = None;
                }
                if let Some(existing) = self
                    .phone_hosts
                    .iter_mut()
                    .find(|h| h.target == view.target)
                {
                    *existing = view;
                } else {
                    self.phone_hosts.push(view);
                }
                self.auto_select_phone_host();
                true
            }
            WorkerEvent::PhoneTokenCreated {
                action_gen,
                target,
                host_name,
                token,
                setup_url,
            } => {
                if let Some(host) = self.phone_hosts.iter_mut().find(|h| h.target == target)
                    && !host.tokens.iter().any(|t| t.id == token.id)
                {
                    host.tokens.push(token.clone());
                }
                let is_current = action_gen == self.phone_action_gen
                    && self.settings_open
                    && self.is_open()
                    && self.phone_selected_target.as_ref() == Some(&target);
                if !is_current {
                    drop(setup_url);
                    return true;
                }
                self.phone_busy = false;
                self.phone_error = None;
                let qr = QrCode::encode(&setup_url, QrLevel::Medium)
                    .or_else(|_| QrCode::encode(&setup_url, QrLevel::Low));
                let Some((qr_pixels, qr_side)) =
                    qr.ok().and_then(|code| code.to_pixels(QUIET_MODULES))
                else {
                    self.phone_error = Some("Could not build QR code for pairing link".to_owned());
                    return true;
                };
                self.phone_pairing = Some(ActivePhonePairing {
                    target,
                    host_name,
                    device_name: token.name,
                    token_id: token.id,
                    setup_url,
                    qr_pixels,
                    qr_side,
                    copied: false,
                });
                true
            }
            WorkerEvent::PhoneTokenRevoked {
                action_gen,
                target,
                token_id,
            } => {
                if let Some(host) = self.phone_hosts.iter_mut().find(|h| h.target == target) {
                    host.tokens.retain(|t| t.id != token_id);
                }
                if self
                    .phone_pairing
                    .as_ref()
                    .is_some_and(|p| p.target == target && p.token_id == token_id)
                {
                    self.phone_pairing = None;
                }
                if self
                    .pending_phone_revoke
                    .as_ref()
                    .is_some_and(|p| p.target == target && p.token_id == token_id)
                {
                    self.pending_phone_revoke = None;
                }
                if action_gen == self.phone_action_gen {
                    self.phone_busy = false;
                    self.phone_error = None;
                }
                true
            }
            WorkerEvent::PhoneActionError {
                action_gen,
                message,
            } => {
                if action_gen != self.phone_action_gen {
                    return false;
                }
                self.phone_busy = false;
                self.phone_error = Some(message);
                true
            }

            WorkerEvent::FatalError(message) => {
                self.say(Notice::Fatal(message));
                true
            }
        }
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

    pub(super) fn is_prompt(&self, asked_at_ms: u64) -> bool {
        self.clock.now_unix_ms().saturating_sub(asked_at_ms) <= PASTE_ON_ARRIVAL_MS
    }

    pub(super) fn fetch(&mut self, id: ItemId) {
        self.fetches.insert(
            id,
            FetchState::Fetching {
                received_bytes: 0,
                total_bytes: 0,
            },
        );
        self.send(WorkerCommand::StartFetch { id });
    }

    pub(super) fn cancel_fetch(&mut self, id: ItemId) {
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
}
