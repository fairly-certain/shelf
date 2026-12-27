//! Card selection, keyboard shortcuts, paste/copy handoff, card menu, preview, and item actions.

use rune::{Haptic, ImpactStrength, Key, KeyEvent, PopupAnchor, PopupMenuRequest, Tx};
use shelf_platform::{ClipboardRepresentation, PasteOutcome};
use shelf_protocol::{ContentKind, ItemId};

use crate::aim::{Act, Aim, Pointer, SEEN_MS, Seen};
use crate::away::{Away, Whereabouts};
use crate::filters::{EscStep, FilterEvent};
use crate::menu::{Action, CardMenu};
use crate::model::CardItem;
use crate::notice::{Notice, UNDO_WINDOW_MS, WhyNot};
use crate::theme::{
    PREVIEW_CHROME_HEIGHT, PREVIEW_HEIGHT, PREVIEW_LINE_HEIGHT, PREVIEW_LINK_HEIGHT,
    PREVIEW_MIN_HEIGHT, SHELF_HEIGHT,
};
use crate::timings::Wait;
use crate::worker::{Content, MAX_PREFETCH_BYTES, Purpose, Timer, WorkerCommand};

use super::caches::count_visual_lines;
use super::{
    ClipboardMark, CloseReason, Copying, Deleted, KEYBOARD_BACK_WITHIN_MS, Panel, Paste, SLICE,
    SettingsPage, ShelfState, ViewMode,
};

/// Cards that ⌘1 to ⌘9 paste.
const NUMBERED: usize = 9;
/// Adaptive paste-handoff polling intervals and deadline.
const PASTE_POLL_FAST_MS: u64 = 2;
const PASTE_POLL_FAST_WINDOW_MS: u64 = 30;
const PASTE_POLL_SLOW_MS: u64 = 5;
const PASTE_DEADLINE_MS: u64 = 160;
const PASTE_CHECKS_CAP: u8 = 60;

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

impl ShelfState {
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

    pub(super) fn apply_view_mode(&mut self, mode: ViewMode, tx: Option<&mut Tx>) {
        self.view_mode = mode;
        self.clear_preview_state();
        self.place_panel();
        if let Some(tx) = tx {
            if self.settings_open {
                if self.settings_page == SettingsPage::General {
                    let key = match mode {
                        ViewMode::Strip => "layout-strip",
                        ViewMode::Stack => "layout-stack",
                    };
                    tx.focus(key, true);
                } else {
                    tx.focus(self.settings_page.key(), true);
                }
                self.pending_settings_refocus.set(true);
            } else if let Some(id) = self.list.selected() {
                tx.scroll_into_view_in(self.list_scroll_key(), id.to_string());
            }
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
    pub(super) fn seek_end(&mut self, tx: &mut Tx) {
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

    pub(super) fn advance_mem_seek_end(&mut self, tx: &mut Tx) {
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
    pub(super) fn drop_waiting(&mut self, which: impl Fn(&(Act, Aim)) -> bool) {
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
            if self.preview_open
                && let Some(selected_idx) = self.list.selected_index()
            {
                self.prefetch_around_index(selected_idx);
            }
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

    pub(super) fn maybe_prefetch_selected(&mut self) {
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
    pub(super) fn do_what_waited(&mut self, tx: &mut Tx) {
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
    pub(super) fn load_what_waits(&self) {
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

    pub(super) fn paste_clip(&mut self, id: ItemId, plain_only: bool, tx: &mut Tx) {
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

    pub(super) fn on_paste_content(
        &mut self,
        id: ItemId,
        plain_only: bool,
        content: Content,
        tx: &mut Tx,
    ) {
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
    pub(super) fn finish_paste(&mut self, waited: bool, tx: &mut Tx) {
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

    pub(super) fn clipboard_mark(&self) -> ClipboardMark {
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

    pub(super) fn on_copy_content(
        &mut self,
        id: ItemId,
        plain_only: bool,
        content: Content,
        tx: &mut Tx,
    ) {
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

    // Preview.

    /// Clears preview state and loaded preview payload without resizing the panel.
    pub(super) fn clear_preview_state(&mut self) {
        self.preview_open = false;
        self.reset_preview_payload();
    }

    /// Closes the quick preview and releases what it had loaded.
    pub(crate) fn close_preview(&mut self, tx: &mut Tx) {
        if self.preview_open {
            self.clear_preview_state();
            if self.is_open() {
                self.place_panel();
            }
            if !self.settings_open
                && let Some(id) = self.list.selected()
            {
                tx.scroll_into_view_in(self.list_scroll_key(), id.to_string());
            }
        }
    }

    pub(crate) fn toggle_preview(&mut self, tx: &mut Tx) {
        if self.preview_open {
            self.close_preview(tx);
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
        self.clear_phone_pairing();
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

    pub(super) fn reset_preview_payload(&mut self) {
        self.preview_full_text = None;
        self.preview_spans = None;
        self.preview_image = None;
        self.preview_trail = None;
        self.preview_staleness = None;
        self.preview_visual_lines = None;
        self.reveal_hidden_chars = false;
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
        // Settings uses native Tab, Space, Return, and radiogroup keys, plus rail/tab category navigation.
        if self.settings_open {
            let plain = !ev.mods.cmd && !ev.mods.alt && !ev.mods.shift && !ev.mods.ctrl;
            if plain {
                let rail = self.settings_rail_mode.get();
                let focused = tx.focused();
                if focused.is_some_and(|k| SettingsPage::from_key(k).is_some()) {
                    if rail {
                        match ev.key {
                            Key::Down => {
                                self.set_settings_page_with_ring(
                                    self.settings_page.next(),
                                    true,
                                    tx,
                                );
                                return true;
                            }
                            Key::Up => {
                                self.set_settings_page_with_ring(
                                    self.settings_page.prev(),
                                    true,
                                    tx,
                                );
                                return true;
                            }
                            Key::Right => {
                                if let Some(key) = self.first_settings_control_key() {
                                    tx.focus(key, true);
                                }
                                return true;
                            }
                            _ => {}
                        }
                    } else {
                        match ev.key {
                            Key::Right => {
                                self.set_settings_page_with_ring(
                                    self.settings_page.next(),
                                    true,
                                    tx,
                                );
                                return true;
                            }
                            Key::Left => {
                                self.set_settings_page_with_ring(
                                    self.settings_page.prev(),
                                    true,
                                    tx,
                                );
                                return true;
                            }
                            _ => {}
                        }
                    }
                } else if rail
                    && ev.key == Key::Left
                    && let Some(k) = focused
                    && !k.starts_with("settings-page-")
                    && k != "done"
                    && !k.starts_with("layout-")
                    && !k.starts_with("retention-")
                    && !k.starts_with("phone-host-")
                {
                    tx.focus(self.settings_page.key(), true);
                    return true;
                }
            }
            return false;
        }
        // The buttons in the bar use the ordinary keys: Tab, Space and Return.
        let answers_wanted = self.notice.as_ref().is_some_and(|n| n.action().is_some())
            || (self.notice.is_none() && !self.pairing.is_empty());
        let on_a_button = tx.focused().is_some_and(|key| key != "search-input");
        if answers_wanted && (on_a_button || ev.key == Key::Tab) {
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
            Key::Text(ref t) if t == " " && !ev.mods.cmd && self.search_edit.text.is_empty() => {
                self.cancel_hold_settle(tx);
                self.toggle_preview(tx);
            }
            _ => return false,
        }
        true
    }

    /// Escape undoes one thing at a time: preview, settings sub-state, settings, search, scopes,
    /// kind, then the panel.
    fn step_back(&mut self, tx: &mut Tx) {
        self.waiting.retain(|(act, _)| !act.is_for_now());
        if self.preview_open {
            self.close_preview(tx);
        } else if self.settings_open {
            if self.phone_pairing.is_some() {
                self.dismiss_phone_pairing(tx);
            } else if self.pending_retention_confirm.is_some() {
                self.cancel_history_retention(tx);
            } else if self.pending_phone_revoke.is_some() {
                self.cancel_revoke_phone_token(tx);
            } else {
                self.toggle_settings(tx);
            }
        } else if self.dispatch_filter(FilterEvent::StepBackEsc, tx) == EscStep::ClosePanel {
            self.hide_shelf(tx);
        }
    }
}
