//! What Shelf is showing and what each key, click, clip and answer does to it.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use rune::{
    AppHandle, DisplayTarget, Haptic, Image, ImageCache, ImpactStrength, Key, KeyEvent, Mods,
    OverlayPlacement, PopupAnchor, PopupMenuRequest, TextEdit, Tx, Waker,
};
use shelf_core::{AgentPolicy, Clock, SystemClock};
use shelf_platform::{ClipboardBackend, ClipboardRepresentation, FakePlatform, PasteOutcome};
use shelf_protocol::{ContentHash, ContentKind, FetchState, ItemId};

use shelf_store::SearchCursor;
use shelf_sync::PairingRequest;

use crate::away::{Away, Whereabouts};
use crate::capture::Capture;
use crate::desktop::Desktop;
use crate::list::{PAGE, ResultList, Slot};
use crate::menu::{Action, CardMenu};
use crate::model::{CodeSpans, FilterTab, SharedSpans};
use crate::notice::{Notice, UNDO_WINDOW_MS, WhyNot};
use crate::pictures::Pictures;
use crate::press::Commands;
use crate::theme::{NOTICE_HEIGHT, NOTICE_WIDTH, PREVIEW_HEIGHT, SHELF_HEIGHT};
#[cfg(debug_assertions)]
use crate::turns::Turns;
use crate::worker::{
    Content, Peer, Purpose, Reading, Search, ShelfWorker, Timer, WorkerCommand, WorkerEvent,
};

/// Decoded thumbnails held at once, unless more than this are on screen.
const MAX_THUMBS: usize = 32;
/// Decoded app icons held at once, unless more than this are on screen.
const MAX_ICONS: usize = 48;
/// Cards whose pictures stay ready while hidden, so the next open is complete on its first frame.
const FIRST_SCREEN: usize = 14;
/// How often, and how many times, to look again for the app being pasted into.
const PASTE_CHECK_MS: u64 = 20;
const PASTE_CHECKS: u8 = 10;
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

/// Where a paste has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Paste {
    /// Waiting for the clip's bytes. The panel is still up.
    Loading(ItemId),
    /// On the clipboard, panel gone, waiting for the target app to have the keyboard.
    Leaving {
        target: Option<i32>,
        checks_left: u8,
        may_press_keys: bool,
    },
}

/// The clipboard as it was when a copy was asked for: what the system counts, and what Shelf heard.
type ClipboardMark = (Option<i64>, u64);

/// A copy waiting for its content.
#[derive(Debug, Clone, Copy)]
struct Copying {
    id: ItemId,
    plain_only: bool,
    /// Copying anything else in the meantime calls it off.
    mark: ClipboardMark,
}

/// Which clip a paste key meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    Selected,
    Place(usize),
}

/// A clip that can still be brought back.
#[derive(Debug)]
struct Deleted {
    slot: Slot,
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

/// Top-level Shelf desktop application state.
pub(crate) struct ShelfState {
    pub(crate) panel: Panel,
    pub(crate) previous_app_pid: Option<i32>,
    pub(crate) search_edit: TextEdit,
    pub(crate) active_filter: FilterTab,
    pub(crate) list: ResultList,
    pub(crate) total_active: u64,
    pub(crate) now_ms: u64,
    /// Cards overlapping the strip's viewport.
    pub(crate) on_screen: Range<usize>,
    pub(crate) thumbs: Pictures,
    pub(crate) icons: Pictures,
    pub(crate) image_cache: Option<ImageCache>,
    pub(crate) preview_open: bool,
    pub(crate) preview_full_text: Option<String>,
    pub(crate) preview_spans: Option<SharedSpans>,
    pub(crate) preview_image: Option<Image>,
    pub(crate) settings_open: bool,
    pub(crate) agent_policy: AgentPolicy,
    pub(crate) accessibility_granted: bool,
    pub(crate) login_item_enabled: bool,
    pub(crate) peers: Vec<Peer>,
    pub(crate) sync_active: bool,
    pub(crate) notice: Option<Notice>,
    pub(crate) worker: Option<ShelfWorker>,
    capture: Option<Capture>,
    pub(crate) app_handle: Option<AppHandle<Self>>,
    pub(crate) desktop: Desktop,
    pub(crate) clock: Arc<dyn Clock>,
    notice_number: u64,
    /// Said at the next open, where showing a bar now would take the keyboard.
    unsaid: Option<Notice>,
    #[cfg(debug_assertions)]
    pub(crate) turns: Turns,
    readings: Readings,
    /// The person has moved the selection since the current search began.
    chose: bool,
    waiting_paste: Option<(Choice, bool)>,
    paste: Option<Paste>,
    deleted: Vec<Deleted>,
    /// The latest word on each fetch that has not finished.
    fetches: HashMap<ItemId, FetchState>,

    /// Return was pressed on a clip that is not here: which, plain or not, and when.
    paste_on_arrival: Option<(ItemId, bool, u64)>,
    copying: Option<Copying>,
    copies_heard: u64,
    pub(crate) menu: Option<CardMenu>,
    pub(crate) pairing: Vec<PairingRequest>,
    commands: Commands,
    /// The shortcut was pressed to close the shelf and has not come up yet. How many more times to
    /// look before closing all the same.
    closing: Option<u8>,
    /// Counts the times the shelf began to wait for the keyboard. Timers of older ones are ignored.
    keyboard_waits: u64,
    /// How many more times to ask for it.
    keyboard_asks: u8,
    /// ⌘ is held, so cards show the number that pastes them.
    pub(crate) shows_numbers: bool,
}

impl std::fmt::Debug for ShelfState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShelfState")
            .field("panel", &self.panel)
            .field("clips", &self.list.len())
            .field("selected", &self.list.selected())
            .field("active_filter", &self.active_filter)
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
            active_filter: FilterTab::All,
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
            settings_open: false,
            agent_policy: AgentPolicy::default(),
            accessibility_granted: true,
            login_item_enabled: false,
            peers: Vec::new(),
            sync_active: false,
            notice: None,
            worker: None,
            capture: None,
            app_handle: None,
            desktop: Desktop::fake(&FakePlatform::new()),
            clock: Arc::new(SystemClock),
            notice_number: 0,
            unsaid: None,
            #[cfg(debug_assertions)]
            turns: Turns::default(),
            readings: Readings::default(),
            chose: false,
            waiting_paste: None,
            paste: None,
            deleted: Vec::new(),
            fetches: HashMap::new(),

            paste_on_arrival: None,
            copying: None,
            copies_heard: 0,
            menu: None,
            pairing: Vec::new(),
            commands: Commands::default(),
            closing: None,
            keyboard_waits: 0,
            keyboard_asks: 0,
            shows_numbers: false,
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
        match Capture::spawn(clipboard, move |snap| {
            send(WorkerCommand::IngestSnapshot(snap));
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
        self.place_panel();
    }

    /// Whether the shelf is, or is about to be, on screen.
    pub(crate) fn is_open(&self) -> bool {
        matches!(self.panel, Panel::Waiting | Panel::Open)
    }

    /// Something was copied. Reading it can take seconds, so another thread does that.
    pub(crate) fn on_clipboard_change(&mut self) {
        self.copies_heard += 1;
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
        let Some(events) = self.worker.as_ref().map(ShelfWorker::drain_events) else {
            return false;
        };
        let mut changed = false;
        for ev in events {
            changed |= self.on_event(ev, tx);
        }
        changed
    }

    pub(crate) fn on_event(&mut self, ev: WorkerEvent, tx: &mut Tx) -> bool {
        match ev {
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
                self.list.adopt_cards(cards);
                self.list.drop_gone(&gone);
                self.load_pictures();
                true
            }
            WorkerEvent::Pictures { thumbs, icons } => {
                if let Some(ref cache) = self.image_cache {
                    for (hash, bytes) in thumbs {
                        self.thumbs.admit(cache, hash, bytes);
                    }
                    for (hash, bytes) in icons {
                        self.icons.admit(cache, hash, bytes);
                    }
                }
                self.is_open()
            }
            WorkerEvent::StoreMutated => {
                self.refresh();
                false
            }
            WorkerEvent::NotKept(why) => {
                self.tell(Notice::NotKept(why), tx);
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
                purpose,
                content,
            } => {
                match purpose {
                    Purpose::Paste => self.on_paste_content(id, content, tx),
                    Purpose::Copy => self.on_copy_content(id, content, tx),
                }
                true
            }
            WorkerEvent::Due(Timer::Keyboard(number)) => {
                if number == self.keyboard_waits {
                    self.on_no_keyboard(tx);
                }
                true
            }
            WorkerEvent::Due(Timer::KeysHeld) => self.close_once_let_go(tx),
            WorkerEvent::Due(Timer::PasteCheck) => {
                self.finish_paste(true, tx);
                true
            }
            WorkerEvent::Due(Timer::NoticeDone(number)) => {
                if number != self.notice_number {
                    return false;
                }
                self.dismiss_notice();
                true
            }
            WorkerEvent::FullTextPreviewLoaded { id, text, code } => {
                if self.list.selected() != Some(id) || !self.preview_open {
                    return false;
                }
                self.preview_spans = code.as_ref().map(CodeSpans::share);
                self.preview_full_text = Some(text);
                true
            }
            WorkerEvent::FullImagePreviewLoaded { id, bytes } => {
                if self.list.selected() != Some(id) || !self.preview_open {
                    return false;
                }
                self.preview_image = self.image_cache.as_ref().map(|c| c.load(bytes));
                true
            }
            WorkerEvent::StatusUpdated {
                agent_policy,
                accessibility_granted,
                login_item_enabled,
                peers,
                sync_active,
                pairing,
            } => {
                self.agent_policy = agent_policy;
                self.accessibility_granted = accessibility_granted;
                self.login_item_enabled = login_item_enabled;
                self.peers = peers;
                self.sync_active = sync_active;
                self.pairing = pairing;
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

    /// No search or reading is under way.
    #[cfg(test)]
    pub(crate) const fn is_settled(&self) -> bool {
        !(self.readings.awaiting || self.readings.refreshing || self.readings.loading_more)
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
        match reading {
            Reading::New => {
                self.list.replace(rows, next);
                self.readings.awaiting = false;
                if !self.chose || self.list.selected().is_none() {
                    self.list.select_first();
                    self.on_screen = 0..self.on_screen.len();
                    tx.scroll_to_instant("strip", 0.0, 0.0);
                }
            }
            Reading::Again => {
                self.readings.refreshing = false;
                let count = rows.len();
                if !self.list.refresh(rows, next) {
                    self.read_again(count * 8);
                    return;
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
            self.select_last(tx);
        }
        self.settle_window();
        if reading == Reading::New
            && let Some((choice, plain)) = self.waiting_paste.take()
        {
            self.paste_choice(choice, plain, tx);
        }
    }

    /// Loads what the visible part of the strip needs and lets go of what it does not.
    fn settle_window(&mut self) {
        let window = self.list.window(&self.on_screen);
        let ids = self.list.trim_to(&window);
        if !ids.is_empty() {
            self.send(WorkerCommand::LoadCards { ids });
        }
        self.load_pictures();
        if self.on_screen.end + PAGE / 2 >= self.list.len() {
            self.load_more(PAGE);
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
            cards().filter_map(|c| c.icon_hash).collect(),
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
        Search {
            text: self.search_edit.text.clone(),
            filter: self.active_filter,
        }
    }

    /// Starts a search from the top. Return waits for its answer.
    pub(crate) fn start_search(&mut self) {
        let search = self.current_search();
        self.readings = Readings {
            generation: self.readings.generation + 1,
            awaiting: self.worker.is_some(),
            searched: Some(search.clone()),
            ..Readings::default()
        };
        self.chose = false;
        self.waiting_paste = None;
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
    /// the list simply starts over.
    fn refresh(&mut self) {
        if !self.is_open() {
            self.start_search();
            return;
        }
        if self.readings.awaiting || self.readings.refreshing || self.readings.loading_more {
            self.readings.stale = true;
            return;
        }
        self.read_again(PAGE);
    }

    fn change(&mut self, cmd: WorkerCommand) {
        self.send(cmd);
        self.read_afresh();
    }

    /// Reads what is on screen again and ignores answers to readings taken before now, so a clip
    /// just deleted, restored, starred or fetched never flickers back.
    fn read_afresh(&mut self) {
        if self.readings.awaiting {
            let (chose, waiting_paste) = (self.chose, self.waiting_paste);
            self.start_search();
            self.chose = chose;
            self.waiting_paste = waiting_paste;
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

    /// Searches again if the text or filter differs from the last search.
    pub(crate) fn search_if_edited(&mut self, tx: &mut Tx) {
        let edited = self
            .readings
            .searched
            .as_ref()
            .is_some_and(|s| s.text != self.search_edit.text || s.filter != self.active_filter);
        if edited || self.readings.searched.is_none() && !self.search_edit.text.is_empty() {
            self.reset_preview_payload();
            tx.scroll_to_instant("strip", 0.0, 0.0);
            self.start_search();
        }
    }

    /// Clears the search box and returns to the latest clips.
    pub(crate) fn clear_search(&mut self, tx: &mut Tx) {
        self.search_edit = TextEdit::new("");
        self.search_if_edited(tx);
    }

    pub(crate) fn set_filter(&mut self, tab: FilterTab, tx: &mut Tx) {
        self.active_filter = tab;
        tx.scroll_into_view_in("filter-scroll", tab.label());
        self.search_if_edited(tx);
    }

    // Choosing one.

    /// Moves the selection by `delta` cards and brings the new one into view.
    pub(crate) fn move_selection(&mut self, delta: isize, tx: &mut Tx) {
        if self.list.step(delta).is_some() {
            self.after_choosing(tx);
        }
    }

    pub(crate) fn select(&mut self, id: ItemId, tx: &mut Tx) {
        if self.list.selected() != Some(id) && self.list.select(id) {
            self.after_choosing(tx);
        }
    }

    fn select_last(&mut self, tx: &mut Tx) {
        self.readings.seeking_end = self.list.next_page().is_some();
        if self.readings.seeking_end {
            self.load_more(usize::MAX / 2);
        } else if self
            .list
            .select_index(self.list.len().saturating_sub(1))
            .is_some()
        {
            self.after_choosing(tx);
        }
    }

    fn after_choosing(&mut self, tx: &mut Tx) {
        self.chose = true;
        self.waiting_paste = None;
        self.paste_on_arrival = None;
        self.reset_preview_payload();
        if let Some(id) = self.list.selected() {
            tx.scroll_into_view_in("strip", id.to_string());
            if self.preview_open {
                self.send(WorkerCommand::LoadFullPreview { id });
            }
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

    // Pasting.

    /// Pastes `choice`, after the search on screen has answered.
    fn paste_choice(&mut self, choice: Choice, plain: bool, tx: &mut Tx) {
        self.search_if_edited(tx);
        if self.readings.awaiting {
            self.waiting_paste = Some((choice, plain));
            return;
        }
        let id = match choice {
            Choice::Selected => self.list.selected(),
            Choice::Place(at) => self.list.slots().get(at).map(|s| s.id),
        };
        if let Some(id) = id {
            self.list.select(id);
            self.paste_clip(id, plain, tx);
        }
    }

    fn paste_clip(&mut self, id: ItemId, plain_only: bool, tx: &mut Tx) {
        if self.paste.is_some() {
            return;
        }
        match self.whereabouts(id) {
            Whereabouts::Here => {}
            Whereabouts::Away(Away { device: None, .. }) => {
                return self.say(Notice::NotDone(Purpose::Paste, WhyNot::NotHere));
            }
            Whereabouts::Coming { .. } | Whereabouts::Offline(_) => {
                let just_asked = self
                    .paste_on_arrival
                    .is_some_and(|(wanted, _, at)| wanted == id && self.is_prompt(at));
                if !just_asked {
                    self.cancel_fetch(id);
                }
                return;
            }
            Whereabouts::Gone(_) | Whereabouts::Changed(_) => {
                return self.say(Notice::CannotFetch);
            }
            Whereabouts::Away(_) | Whereabouts::Failed(_) => {
                self.dismiss_notice();
                self.paste_on_arrival = Some((id, plain_only, self.clock.now_unix_ms()));
                return self.fetch(id);
            }
        }
        tx.haptic(Haptic::Impact(ImpactStrength::Light));
        self.dismiss_notice();
        self.paste = Some(Paste::Loading(id));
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

    fn on_paste_content(&mut self, id: ItemId, content: Content, tx: &mut Tx) {
        // The panel was closed or something else chosen since. Never paste late.
        if self.paste != Some(Paste::Loading(id)) {
            return;
        }
        self.paste = None;
        let put = self
            .unpack(content)
            .and_then(|items| match self.desktop.write_items(&items) {
                true => Ok(()),
                false => Err(WhyNot::Refused),
            });
        if let Err(why) = put {
            return self.say(Notice::NotDone(Purpose::Paste, why));
        }
        let target = self.previous_app_pid;
        self.hide_shelf(tx);
        if let Some(pid) = target
            && self.desktop.front_pid() != Some(pid)
        {
            self.desktop.activate(pid);
        }
        self.paste = Some(Paste::Leaving {
            target,
            checks_left: PASTE_CHECKS,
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
            target,
            checks_left,
            may_press_keys,
        }) = self.paste
        else {
            return;
        };
        let target_in_front = match target {
            Some(pid) => self.desktop.front_pid() == Some(pid),
            None => !self.desktop.knows_front_app,
        };
        let left = waited || self.panel != Panel::Closing;
        if left && (target_in_front || !may_press_keys) {
            self.paste = None;
            // Without permission nothing is pressed. On Linux asking anyway is what tells the person.
            let outcome = if may_press_keys || cfg!(target_os = "linux") {
                self.desktop.press_paste()
            } else {
                None
            };
            match outcome {
                Some(PasteOutcome::Pasted) => {}
                Some(PasteOutcome::PastedDuringSecureInput) => {
                    self.show_notice_bar(Notice::SecureInput, tx);
                }
                // The Linux backend has already said this with a desktop notification.
                Some(PasteOutcome::CopiedOnlyNoAccessibility) if cfg!(target_os = "linux") => {}
                Some(PasteOutcome::CopiedOnlyNoAccessibility) | None => {
                    self.show_notice_bar(Notice::MayNotPressKeys, tx);
                }
            }
        } else if checks_left == 0 {
            self.paste = None;
            self.show_notice_bar(Notice::PasteYourself, tx);
        } else {
            self.paste = Some(Paste::Leaving {
                target,
                checks_left: checks_left - 1,
                may_press_keys,
            });
            self.start_timer(Timer::PasteCheck, PASTE_CHECK_MS);
        }
    }

    // Copying.

    fn clipboard_mark(&self) -> ClipboardMark {
        (self.desktop.clipboard_version(), self.copies_heard)
    }

    /// Puts a clip on the clipboard and leaves everything else as it is.
    fn copy_clip(&mut self, id: ItemId, plain_only: bool) {
        let copying = Copying {
            id,
            plain_only,
            mark: self.clipboard_mark(),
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

    fn on_copy_content(&mut self, id: ItemId, content: Content, tx: &mut Tx) {
        let Some(copying) = self.copying.take_if(|c| c.id == id) else {
            return;
        };
        if copying.mark != self.clipboard_mark() {
            return;
        }
        let put = self
            .unpack(content)
            .and_then(|items| match self.desktop.write_items(&items) {
                true => Ok(()),
                false => Err(WhyNot::Refused),
            });
        match put {
            Ok(()) => {
                self.send(WorkerCommand::Copied { id });
                self.tell(Notice::Copied, tx);
            }
            Err(why) => self.tell(Notice::NotDone(Purpose::Copy, why), tx),
        }
    }

    // The menu on a card.

    pub(crate) fn open_menu(&mut self, id: ItemId, anchor: impl Into<PopupAnchor>, tx: &mut Tx) {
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
            _ => self.close_menu(tx),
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

    // Clips whose content is on another device.

    /// Where the content of a listed clip is.
    pub(crate) fn whereabouts(&self, id: ItemId) -> Whereabouts<'_> {
        Whereabouts::of(
            self.list.card(id).and_then(|c| c.away.as_ref()),
            self.fetches.get(&id),
        )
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
                self.list.edit_card(id, |card| card.away = None);
                self.read_afresh();
                self.on_arrival(id, tx);
            }
            FetchState::Cancelled => {
                self.fetches.remove(&id);
            }
            // The person cancelled, and this was already on its way.
            FetchState::Fetching { .. } | FetchState::Offline
                if !self.fetches.contains_key(&id) => {}
            state => {
                self.fetches.insert(id, state);
            }
        }
    }

    fn on_arrival(&mut self, id: ItemId, tx: &mut Tx) {
        if let Some(copying) = self.copying.filter(|c| c.id == id) {
            if copying.mark == self.clipboard_mark() {
                self.copy_clip(id, copying.plain_only);
            } else {
                self.copying = None;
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

    pub(crate) fn answer_pairing(&mut self, allow: bool) {
        if !self.pairing.is_empty() {
            let endpoint_id = self.pairing.remove(0).endpoint_id;
            self.send(WorkerCommand::AnswerPairing { endpoint_id, allow });
        }
    }

    // Keeping and deleting.

    /// Toggles Saved / Starred (`⌘S`) on the selected card.
    pub(crate) fn toggle_saved_selected(&mut self) {
        if let Some((id, saved)) = self.list.selected_card().map(|c| (c.id, !c.is_saved)) {
            self.set_saved(id, saved);
        }
    }

    fn set_saved(&mut self, id: ItemId, saved: bool) {
        self.list.edit_card(id, |card| card.is_saved = saved);
        self.list.hold(id);
        self.change(WorkerCommand::ToggleSaved { id, saved });
    }

    /// Takes the selected card away, with ten seconds to change your mind.
    pub(crate) fn delete_selected(&mut self, tx: &mut Tx) {
        if let Some(id) = self.list.selected() {
            self.delete(id, tx);
        }
    }

    fn delete(&mut self, id: ItemId, tx: &mut Tx) {
        let Some(slot) = self.list.remove(id) else {
            return;
        };
        if self.fetches.contains_key(&id) {
            self.cancel_fetch(id);
        }
        let now = self.clock.now_unix_ms();
        self.deleted.retain(|d| d.until_ms > now);
        self.deleted.push(Deleted {
            slot,
            until_ms: now + UNDO_WINDOW_MS,
        });
        self.after_choosing(tx);
        self.change(WorkerCommand::DeleteItem { id });
        self.say(Notice::Deleted);
    }

    /// Brings back the last clip deleted, if there is still time. Returns whether there was one.
    fn undo_delete(&mut self, tx: &mut Tx) -> bool {
        let now = self.clock.now_unix_ms();
        self.deleted.retain(|d| d.until_ms > now);
        let Some(Deleted { slot, .. }) = self.deleted.pop() else {
            return false;
        };
        let id = slot.id;
        if !self.list.contains(id) {
            self.list.insert(slot);
        }
        self.dismiss_notice();
        self.select(id, tx);
        self.change(WorkerCommand::RestoreItem { id });
        true
    }

    // Saying things.

    fn say(&mut self, notice: Notice) {
        self.notice_number += 1;
        if let Some(after_ms) = notice.lasts_ms() {
            self.start_timer(Timer::NoticeDone(self.notice_number), after_ms);
        }
        self.notice = Some(notice);
    }

    /// Says something nobody asked about. If the shelf is closed, a small bar says it.
    fn tell(&mut self, notice: Notice, tx: &mut Tx) {
        if self.is_open() {
            self.say(notice);
        } else if cfg!(target_os = "macos") {
            self.show_notice_bar(notice, tx);
        } else {
            self.unsaid = Some(notice);
        }
    }

    pub(crate) fn dismiss_notice(&mut self) {
        if matches!(self.notice, Some(Notice::Fatal(_))) {
            return;
        }
        self.notice = None;
        if self.panel == Panel::NoticeBar {
            self.panel = Panel::Closed;
            if let Some(ref handle) = self.app_handle {
                handle.hide();
            }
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
            self.dismiss_notice();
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
        if checks_left == 0 || !self.commands.is_letter_down() {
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
        match (self.panel, focused) {
            (Panel::Waiting, true) => self.panel = Panel::Open,
            (Panel::Open, false) if self.menu.is_some() => self.panel = Panel::Waiting,
            (Panel::Open, false) if self.desktop.is_linux() && self.closing.is_none() => {
                self.panel = Panel::Waiting;
                self.keyboard_asks = 0;
                self.wait_for_keyboard(KEYBOARD_BACK_WITHIN_MS);
            }
            (Panel::Open, false) => {
                self.hide_shelf(tx);
                self.panel = Panel::Closed;
            }
            (Panel::Closing, false) => {
                self.panel = Panel::Closed;
                self.finish_paste(false, tx);
            }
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
            self.hide_shelf(tx);
            return;
        }
        trace_lifecycle("asking for the keyboard again");
        self.keyboard_asks -= 1;
        #[cfg(target_os = "linux")]
        self.send(WorkerCommand::LeaveOverview);
        self.desktop.ask_for_keyboard();
        self.wait_for_keyboard(KEYBOARD_COMES_WITHIN_MS);
    }

    /// Holding ⌘ shows which number pastes which card.
    pub(crate) const fn handle_modifiers(&mut self, mods: Mods, _tx: &mut Tx) {
        self.shows_numbers = mods.cmd && !mods.shift && !mods.alt;
    }

    /// Shows the shelf on the active display. Search, filter and selection were reset when it was
    /// last hidden, so the first frame is already the right one.
    fn show_shelf(&mut self, activation_token: Option<String>, tx: &mut Tx) {
        let now_ms = self.clock.now_unix_ms();
        trace_lifecycle(&format!(
            "show_shelf (has_token={})",
            activation_token.as_deref().is_some_and(|t| !t.is_empty())
        ));
        self.previous_app_pid = self.desktop.front_pid();
        // A paste still waiting for its app is over. It must not arrive in the panel or later.
        self.paste = None;
        self.panel = Panel::Waiting;
        self.now_ms = now_ms;
        self.deleted.retain(|d| d.until_ms > now_ms);
        if let Some(last) = self.deleted.last() {
            let left = last.until_ms - now_ms;
            self.notice_number += 1;
            self.notice = Some(Notice::Deleted);
            self.start_timer(Timer::NoticeDone(self.notice_number), left);
        } else if !matches!(self.notice, Some(Notice::Fatal(_))) {
            self.notice = None;
            if let Some(notice) = self.unsaid.take() {
                self.say(notice);
            }
        }

        self.place_panel();
        if let Some(ref handle) = self.app_handle {
            match activation_token.filter(|token| !token.is_empty()) {
                Some(token) => handle.activate(token),
                None if cfg!(target_os = "macos") => {
                    handle.show();
                    handle.focus();
                }
                None => handle.open(),
            }
        }
        self.expect_keyboard();
        let sees_keys = self.desktop.watch_keys(true);
        self.commands.watch(sees_keys);
        tx.focus("search-input", false);
        self.start_search();
        self.send(WorkerCommand::RefreshStatus);
    }

    /// Hides the panel (never calling `[NSApp hide:]` so `.accessory()` + `nonactivating_panel` can
    /// always reveal cleanly) and gets the next open ready.
    pub(crate) fn hide_shelf(&mut self, tx: &mut Tx) {
        trace_lifecycle("hide_shelf");
        self.panel = match self.panel {
            Panel::Open => Panel::Closing,
            _ => Panel::Closed,
        };
        self.closing = None;
        self.commands.see(self.desktop.key_moves());
        self.commands.watch(false);
        self.desktop.watch_keys(false);
        self.shows_numbers = false;
        self.menu = None;
        self.paste = None;
        self.paste_on_arrival = None;
        self.close_preview();
        self.settings_open = false;
        if !matches!(self.notice, Some(Notice::Fatal(_))) {
            self.notice = None;
        }
        if let Some(ref handle) = self.app_handle {
            handle.hide();
        }
        self.search_edit = TextEdit::new("");
        self.active_filter = FilterTab::All;
        self.list.rewind();
        self.on_screen = 0..self.on_screen.len();
        tx.scroll_to_instant("strip", 0.0, 0.0);
        self.start_search();
        self.trim_memory(false);
    }

    /// Lets go of what is not needed. Invoked on hide and by Rune's rest, trim and memory-warning
    /// hooks. While hidden the first screen's pictures stay, unless memory is short.
    pub(crate) fn trim_memory(&mut self, urgent: bool) -> bool {
        if !self.is_open() {
            let first = if urgent {
                0
            } else {
                FIRST_SCREEN.max(self.on_screen.len())
            };
            let (thumbs, icons) = self.pictures_in(0..first);
            self.thumbs.keep_only(&thumbs);
            self.icons.keep_only(&icons);
        }
        self.send(WorkerCommand::TrimMemory);
        false
    }

    // Preview.

    /// Closes the quick preview and releases what it had loaded.
    pub(crate) fn close_preview(&mut self) {
        if self.preview_open {
            self.preview_open = false;
            self.reset_preview_payload();
            self.place_panel();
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
        self.preview_open = true;
        self.settings_open = false;
        self.place_panel();
        if self.preview_needs_bytes(id)
            && matches!(self.whereabouts(id), Whereabouts::Away(away) if away.device.is_some())
        {
            self.fetch(id);
        }
        self.send(WorkerCommand::LoadFullPreview { id });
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
    }

    pub(crate) fn toggle_settings(&mut self, tx: &mut Tx) {
        self.settings_open = !self.settings_open;
        self.close_preview();
        if self.settings_open {
            self.send(WorkerCommand::RefreshStatus);
            tx.focus("open-at-login", false);
        } else {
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
            self.step_back(tx);
            return true;
        }
        if ev.is_command(',') {
            self.toggle_settings(tx);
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
        match ev.key {
            Key::Command('c') if !ev.mods.shift => {
                // Selected text wins, in the search box and in the preview.
                let in_box = tx.text_focused() && !self.search_edit.selected().is_empty();
                let in_preview = tx.text_selection().is_some_and(|t| !t.text().is_empty());
                let Some(id) = self.list.selected() else {
                    return false;
                };
                if in_box || in_preview {
                    return false;
                }
                self.copy_clip(id, false);
            }
            Key::ContextMenu => return self.open_menu_by_key(tx),
            Key::Function(10) if ev.mods.shift => return self.open_menu_by_key(tx),
            Key::Enter => self.paste_choice(Choice::Selected, ev.mods.shift, tx),
            Key::Home if moves => self.move_selection(isize::MIN, tx),
            Key::Left if moves && ev.mods.cmd => self.move_selection(isize::MIN, tx),
            Key::End if moves => self.select_last(tx),
            Key::Right if moves && ev.mods.cmd => self.select_last(tx),
            Key::Left | Key::Up if moves => self.move_selection(-1, tx),
            Key::Right | Key::Down if moves => self.move_selection(1, tx),
            Key::PageUp => self.move_selection(-page.max(1), tx),
            Key::PageDown => self.move_selection(page.max(1), tx),
            Key::Tab => {
                let next = if ev.mods.shift {
                    self.active_filter.prev()
                } else {
                    self.active_filter.next()
                };
                self.set_filter(next, tx);
            }
            Key::Backspace if ev.mods.cmd => {
                // As in any text field, ⌘⌫ clears an active search. ⌘⇧⌫, or ⌘⌫ on an empty
                // search, deletes the selected clip.
                if ev.mods.shift || self.search_edit.text.is_empty() {
                    self.delete_selected(tx);
                } else {
                    self.clear_search(tx);
                }
            }
            // Only without Shift: ⌘⇧3, ⌘⇧4 and ⌘⇧5 take screenshots on a Mac.
            Key::Command(digit @ '1'..='9') if !ev.mods.shift => {
                self.paste_choice(Choice::Place(digit as usize - '1' as usize), false, tx);
            }
            Key::Command('s') => self.toggle_saved_selected(),
            Key::Command('z') if !ev.mods.shift => return self.undo_delete(tx),
            Key::Text(ref t)
                if t == " "
                    && !ev.mods.cmd
                    && (self.search_edit.text.is_empty() || self.preview_open) =>
            {
                self.toggle_preview();
            }
            _ => return false,
        }
        true
    }

    fn open_menu_by_key(&mut self, tx: &mut Tx) -> bool {
        let Some(id) = self.list.selected() else {
            return false;
        };
        self.open_menu(id, id.to_string(), tx);
        true
    }

    /// Escape undoes one thing at a time: preview, settings, search, filter, then the panel.
    fn step_back(&mut self, tx: &mut Tx) {
        self.waiting_paste = None;
        if self.preview_open {
            self.close_preview();
        } else if self.settings_open {
            self.toggle_settings(tx);
        } else if !self.search_edit.text.is_empty() {
            self.clear_search(tx);
        } else if self.active_filter != FilterTab::All {
            self.set_filter(FilterTab::All, tx);
        } else {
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

    pub(crate) fn update_agent_policy(&mut self, edit: impl FnOnce(&mut AgentPolicy)) {
        edit(&mut self.agent_policy);
        self.send(WorkerCommand::UpdateAgentPolicy(self.agent_policy.clone()));
    }

    /// Docks the window at the bottom of the active display. The shelf takes the whole width and
    /// grows upwards for a preview. A notice is a short bar in the middle.
    fn place_panel(&self) {
        let Some(ref handle) = self.app_handle else {
            return;
        };
        let height = match self.panel {
            Panel::Closed | Panel::Closing => return,
            Panel::NoticeBar => NOTICE_HEIGHT,
            Panel::Waiting | Panel::Open if self.preview_open => PREVIEW_HEIGHT,
            Panel::Waiting | Panel::Open => SHELF_HEIGHT,
        };
        let Some(bounds) = active_bounds(height) else {
            return;
        };
        let width = if height < SHELF_HEIGHT {
            NOTICE_WIDTH.min(bounds.width)
        } else {
            bounds.width
        };
        let inset = if height < SHELF_HEIGHT {
            (bounds.width - width) * 0.5
        } else {
            0.0
        };
        let x = bounds.x + inset;
        #[cfg(target_os = "linux")]
        shelf_platform::linux::dock(shelf_platform::ShelfBounds { x, width, ..bounds });
        handle.place(
            DisplayTarget::Primary,
            OverlayPlacement::Rect {
                x,
                y: bounds.y,
                width,
                height,
            },
        );
    }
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

fn trace_lifecycle(msg: &str) {
    if std::env::var_os("SHELF_DEBUG_LIFECYCLE").is_some() {
        eprintln!("shelf-desktop[{}]: {msg}", SystemClock.now_unix_ms());
    }
}
