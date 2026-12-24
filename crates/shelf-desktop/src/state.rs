//! Central UI state, keyboard shortcuts, memory trimming, and main-thread AppKit hand-offs for
//! `shelf-desktop`.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use rune::{
    AppHandle, DisplayTarget, Haptic, Image, ImageCache, ImpactStrength, Key, KeyEvent,
    OverlayPlacement, Span, TextEdit, Tx, Waker,
};
use rune_highlights::Highlighter;
use shelf_core::{AgentPolicy, Clock, SystemClock};
use shelf_protocol::{ContentHash, ItemDetails, ItemId};
use shelf_store::StoreStats;

use crate::model::{CardItem, FilterTab, highlight_code};
use crate::theme::SHELF_HEIGHT;
use crate::worker::{ShelfWorker, WorkerCommand, WorkerEvent};

/// Maximum number of cards loaded per window query (virtualised strip keeps memory flat).
const QUERY_LIMIT: usize = 60;
/// Cap on decoded thumbnail `Image` handles retained while open.
const MAX_CACHED_THUMBS: usize = 24;
/// Cap on decoded app-icon `Image` handles retained while open.
const MAX_CACHED_ICONS: usize = 24;
/// Maximum number of 20 ms focus-transfer checks (~120 ms) before firing `⌘V`.
const PASTE_FOCUS_MAX_ATTEMPTS: u8 = 6;
/// Grace period after showing before `on_focus(false)` may auto-hide the shelf.
/// On Wayland/GNOME, global shortcut release and initial `xdg_toplevel` map can briefly bounce
/// focus right after mapping; ignoring focus-loss within this window prevents instant flash-hide.
#[cfg(target_os = "linux")]
const FOCUS_HIDE_GRACE_MS: u64 = 400;
#[cfg(not(target_os = "linux"))]
const FOCUS_HIDE_GRACE_MS: u64 = 150;
/// Debounce window suppressing accidental duplicate toggle bursts (e.g. shortcut key-repeat).
const TOGGLE_DEBOUNCE_MS: u64 = 200;

#[derive(Debug, Clone, Copy)]
struct PendingPaste {
    target_pid: Option<i32>,
    attempts_left: u8,
}

/// Top-level Shelf desktop application state.
pub(crate) struct ShelfState {
    pub(crate) visible: bool,
    pub(crate) previous_app_pid: Option<i32>,
    pub(crate) search_edit: TextEdit,
    pub(crate) active_filter: FilterTab,
    pub(crate) selected_idx: usize,
    pub(crate) items: Vec<CardItem>,
    pub(crate) total_active: u64,
    pub(crate) search_request_id: u64,
    pub(crate) thumbs: HashMap<ContentHash, Image>,
    pub(crate) app_icons: HashMap<ContentHash, Image>,
    pub(crate) image_cache: Option<ImageCache>,
    pub(crate) highlighter: Highlighter,
    pub(crate) preview_open: bool,
    pub(crate) preview_full_text: Option<String>,
    pub(crate) preview_spans_dark: Rc<[Span]>,
    pub(crate) preview_spans_light: Rc<[Span]>,
    pub(crate) preview_image: Option<Image>,
    pub(crate) settings_open: bool,
    pub(crate) agent_policy: AgentPolicy,
    pub(crate) stats: Option<StoreStats>,
    pub(crate) accessibility_granted: bool,
    pub(crate) login_item_enabled: bool,
    pub(crate) ipc_listening: bool,
    pub(crate) sync_peer_count: usize,
    pub(crate) sync_active: bool,
    pub(crate) status_toast: Option<String>,
    pub(crate) worker: Option<ShelfWorker>,
    pub(crate) app_handle: Option<AppHandle<Self>>,
    last_queried_text: String,
    last_queried_filter: FilterTab,
    pending_scroll_reset: bool,
    pending_paste: Option<PendingPaste>,
    shown_at_ms: u64,
    last_toggle_ms: u64,
    received_focus_since_show: bool,
}

impl std::fmt::Debug for ShelfState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShelfState")
            .field("visible", &self.visible)
            .field("items_len", &self.items.len())
            .field("selected_idx", &self.selected_idx)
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
            visible: true,
            previous_app_pid: None,
            search_edit: TextEdit::new(""),
            active_filter: FilterTab::All,
            selected_idx: 0,
            items: Vec::new(),
            total_active: 0,
            search_request_id: 0,
            thumbs: HashMap::new(),
            app_icons: HashMap::new(),
            image_cache: None,
            highlighter: Highlighter::new(),
            preview_open: false,
            preview_full_text: None,
            preview_spans_dark: Rc::from([]),
            preview_spans_light: Rc::from([]),
            preview_image: None,
            settings_open: false,
            agent_policy: AgentPolicy::default(),
            stats: Some(StoreStats {
                active_items: 23_095,
                saved_items: 14,
                tombstoned_items: 0,
                source_apps: 113,
                sync_ops: 0,
                db_bytes: 52_617_216,
            }),
            accessibility_granted: true,
            login_item_enabled: false,
            ipc_listening: true,
            sync_peer_count: 0,
            sync_active: false,
            status_toast: None,
            worker: None,
            app_handle: None,
            last_queried_text: String::new(),
            last_queried_filter: FilterTab::All,
            pending_scroll_reset: false,
            pending_paste: None,
            shown_at_ms: 0,
            last_toggle_ms: 0,
            received_focus_since_show: false,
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
        s.visible = start_visible;
        s.stats = None;
        s.worker = Some(worker);
        s.app_handle = Some(app_handle);
        if start_visible {
            s.request_query();
        }
        s
    }

    /// Wires Rune's [`Waker`] into both [`ImageCache`] and [`ShelfWorker`].
    pub(crate) fn setup(&mut self, waker: Waker) {
        self.image_cache = Some(ImageCache::new(waker.clone()));
        if let Some(ref worker) = self.worker {
            worker.set_waker(waker);
        }
        if self.visible {
            self.position_on_active_display();
        }
    }

    /// Called by Rune's `App::on_clipboard_change` strictly on the main thread.
    pub(crate) fn capture_clipboard_on_main_thread(&mut self) {
        // On Linux, never spawn a clipboard helper while Shelf itself is visible and focused:
        // on compositors without data-control, `wl-paste` creates a temporary popup that steals
        // focus from Shelf and bounces `on_focus(false)` back to us.
        #[cfg(target_os = "linux")]
        if self.visible {
            return;
        }
        if let Some(snap) = read_live_clipboard_on_main_thread()
            && let Some(ref worker) = self.worker
        {
            worker.send(WorkerCommand::IngestSnapshot(snap));
        }
    }

    /// Drains background worker events on each Rune poll tick without blocking.
    pub(crate) fn poll(&mut self, _t: f64, tx: &mut Tx) -> bool {
        if self.visible
            && (self.search_edit.text != self.last_queried_text
                || self.active_filter != self.last_queried_filter)
        {
            self.on_search_changed(tx);
        }
        let Some(events) = self.worker.as_ref().map(ShelfWorker::drain_events) else {
            return false;
        };
        if events.is_empty() {
            return false;
        }
        let mut changed = false;
        for ev in events {
            match ev {
                WorkerEvent::QueryResult {
                    request_id,
                    items,
                    total_active,
                    now_ms,
                    thumb_bytes,
                    icon_bytes,
                } => {
                    if request_id < self.search_request_id {
                        continue;
                    }
                    self.total_active = total_active;
                    self.items = items
                        .iter()
                        .map(|clip| CardItem::from_clip(clip, now_ms, &mut self.highlighter))
                        .collect();
                    self.highlighter.shrink_idle();
                    if self.selected_idx >= self.items.len() {
                        self.selected_idx = 0;
                    }
                    self.load_images_into_cache(thumb_bytes, icon_bytes);
                    if self.pending_scroll_reset {
                        self.pending_scroll_reset = false;
                        tx.scroll_to_instant("strip", 0.0, 0.0);
                    }
                    changed = true;
                }
                WorkerEvent::StoreMutated => {
                    if self.visible {
                        self.request_query();
                    }
                }
                WorkerEvent::ToggleRequested { activation_token } => {
                    self.toggle_shelf_with_token(activation_token, tx);
                    changed = true;
                }
                WorkerEvent::PasteReady { reps, target_pid } => {
                    if write_pasteboard_and_activate_on_main_thread(&reps, target_pid) {
                        self.pending_paste = Some(PendingPaste {
                            target_pid,
                            attempts_left: PASTE_FOCUS_MAX_ATTEMPTS,
                        });
                        if let Some(ref worker) = self.worker {
                            worker.send(WorkerCommand::SchedulePasteTick);
                        }
                    } else {
                        self.status_toast = Some("Could not write to clipboard".into());
                        changed = true;
                    }
                }
                WorkerEvent::PasteTick => {
                    if let Some(mut pending) = self.pending_paste {
                        let focused = pending.target_pid.is_none()
                            || frontmost_pid_on_main_thread() == pending.target_pid;
                        if focused || pending.attempts_left == 0 {
                            self.pending_paste = None;
                            let outcome = send_paste_shortcut_on_main_thread();
                            self.status_toast = match outcome {
                                Some(shelf_platform::PasteOutcome::Pasted) => None,
                                Some(shelf_platform::PasteOutcome::PastedDuringSecureInput) => {
                                    Some("Secure input is on. If nothing appeared, press ⌘V".into())
                                }
                                Some(shelf_platform::PasteOutcome::CopiedOnlyNoAccessibility) => {
                                    Some(
                                        "Copied to clipboard (grant Accessibility for auto-paste)"
                                            .into(),
                                    )
                                }
                                None => Some("Copied to clipboard".into()),
                            };
                            changed = true;
                        } else {
                            pending.attempts_left -= 1;
                            self.pending_paste = Some(pending);
                            if let Some(ref worker) = self.worker {
                                worker.send(WorkerCommand::SchedulePasteTick);
                            }
                        }
                    }
                }
                WorkerEvent::FullTextPreviewLoaded { id, text } => {
                    if let Some(lang) = self.selected_item().filter(|it| it.id == id).map(|it| {
                        if let ItemDetails::Code(ref m) = it.details {
                            Some(m.language)
                        } else {
                            None
                        }
                    }) {
                        let (dark_spans, light_spans) = match lang {
                            Some(code_lang) => {
                                highlight_code(&text, code_lang, &mut self.highlighter)
                            }
                            None => (Rc::from([]), Rc::from([])),
                        };
                        self.preview_spans_dark = dark_spans;
                        self.preview_spans_light = light_spans;
                        self.preview_full_text = Some(text);
                        changed = true;
                    }
                }
                WorkerEvent::FullImagePreviewLoaded { id, bytes } => {
                    if self.selected_item().is_some_and(|it| it.id == id)
                        && let Some(ref cache) = self.image_cache
                    {
                        self.preview_image = Some(cache.load(bytes));
                        changed = true;
                    }
                }
                WorkerEvent::StatusUpdated {
                    stats,
                    agent_policy,
                    accessibility_granted,
                    login_item_enabled,
                    ipc_listening,
                    sync_peer_count,
                    sync_active,
                } => {
                    self.stats = Some(stats);
                    self.agent_policy = agent_policy;
                    self.accessibility_granted = accessibility_granted;
                    self.login_item_enabled = login_item_enabled;
                    self.ipc_listening = ipc_listening;
                    self.sync_peer_count = sync_peer_count;
                    self.sync_active = sync_active;
                    changed = true;
                }
                WorkerEvent::FetchUpdate { id: _, state: _ } => {
                    changed = true;
                }
                WorkerEvent::FatalError(msg) => {
                    self.status_toast = Some(msg);
                    changed = true;
                }
            }
        }
        let _ = tx;
        changed
    }

    /// Global `⌘⇧B` toggle: shows docked at the bottom of the active display, or hides and trims
    /// decoded textures/SQLite memory immediately.
    pub(crate) fn toggle_shelf(&mut self, tx: &mut Tx) {
        self.toggle_shelf_with_token(None, tx);
    }

    /// Toggles visibility with an optional Wayland/X11 compositor activation token forwarded by
    /// `shelf toggle`, debouncing rapid duplicate bursts (< 200 ms).
    pub(crate) fn toggle_shelf_with_token(
        &mut self,
        activation_token: Option<String>,
        tx: &mut Tx,
    ) {
        let now_ms = SystemClock.now_unix_ms();
        self.toggle_shelf_at(activation_token, now_ms, tx);
    }

    pub(crate) fn toggle_shelf_at(
        &mut self,
        activation_token: Option<String>,
        now_ms: u64,
        tx: &mut Tx,
    ) {
        if self.last_toggle_ms != 0
            && now_ms.saturating_sub(self.last_toggle_ms) < TOGGLE_DEBOUNCE_MS
        {
            trace_lifecycle("toggle ignored (debounced)");
            return;
        }
        self.last_toggle_ms = now_ms;
        if self.visible {
            self.hide_shelf(tx);
        } else {
            self.show_shelf_at(activation_token, now_ms, tx);
        }
    }

    /// Handles native window focus changes safely across macOS and Linux/Wayland.
    ///
    /// Ignores focus loss until the window has actually received focus after showing and the
    /// post-show grace window has elapsed, preventing GNOME/Wayland shortcut release or initial
    /// map configures from immediately dismissing the shelf.
    pub(crate) fn handle_focus_change(&mut self, focused: bool, tx: &mut Tx) {
        let now_ms = SystemClock.now_unix_ms();
        self.handle_focus_change_at(focused, now_ms, tx);
    }

    pub(crate) fn handle_focus_change_at(&mut self, focused: bool, now_ms: u64, tx: &mut Tx) {
        if focused {
            let first_focus_after_show = self.visible && !self.received_focus_since_show;
            if self.visible {
                self.received_focus_since_show = true;
            }
            // On Linux/XWayland, GNOME Mutter re-centers newly mapped windows; re-applying bottom
            // docking on the first focus event after map snaps Shelf flush to the bottom edge.
            #[cfg(target_os = "linux")]
            if first_focus_after_show {
                self.position_on_active_display();
            }
            let _ = first_focus_after_show;
            trace_lifecycle("focus gained");
            return;
        }
        if !self.visible {
            return;
        }
        let elapsed_ms = now_ms.saturating_sub(self.shown_at_ms);
        if !self.received_focus_since_show || elapsed_ms < FOCUS_HIDE_GRACE_MS {
            trace_lifecycle(&format!(
                "focus loss ignored (received_focus={}, elapsed_ms={elapsed_ms})",
                self.received_focus_since_show
            ));
            return;
        }
        trace_lifecycle(&format!(
            "focus loss hiding shelf (elapsed_ms={elapsed_ms})"
        ));
        self.hide_shelf(tx);
    }

    /// Captures previous active PID, resets search/filter back to latest clips, docks & resizes to
    /// the active display's bottom edge, focuses search, and refreshes cards.
    #[cfg(test)]
    pub(crate) fn show_shelf(&mut self, tx: &mut Tx) {
        let now_ms = SystemClock.now_unix_ms();
        self.show_shelf_at(None, now_ms, tx);
    }

    fn show_shelf_at(&mut self, activation_token: Option<String>, now_ms: u64, tx: &mut Tx) {
        trace_lifecycle(&format!(
            "show_shelf (has_token={})",
            activation_token.as_deref().is_some_and(|t| !t.is_empty())
        ));
        self.previous_app_pid = frontmost_pid_on_main_thread();
        self.pending_paste = None;
        self.visible = true;
        self.shown_at_ms = now_ms;
        self.received_focus_since_show = false;
        self.close_preview();
        self.settings_open = false;
        self.status_toast = None;
        self.search_edit = TextEdit::new("");
        self.active_filter = FilterTab::All;
        self.selected_idx = 0;
        self.pending_scroll_reset = true;

        self.position_on_active_display();
        if let Some(ref handle) = self.app_handle {
            #[cfg(target_os = "macos")]
            {
                let _ = activation_token;
                handle.show();
                handle.focus();
            }
            #[cfg(not(target_os = "macos"))]
            {
                if let Some(token) = activation_token.filter(|t| !t.is_empty()) {
                    handle.activate(token);
                } else {
                    handle.open();
                }
            }
        }
        tx.scroll_to_instant("strip", 0.0, 0.0);
        tx.focus("search-input", false);
        tx.haptic(Haptic::Selection);
        self.request_query();
        if let Some(ref worker) = self.worker {
            worker.send(WorkerCommand::RefreshStatus);
        }
    }

    /// Hides the bottom shelf panel (never calling `[NSApp hide:]` so `.accessory()` +
    /// `nonactivating_panel` can always reveal cleanly) and drops decoded textures immediately.
    pub(crate) fn hide_shelf(&mut self, _tx: &mut Tx) {
        trace_lifecycle("hide_shelf");
        self.visible = false;
        self.received_focus_since_show = false;
        self.close_preview();
        self.settings_open = false;
        if let Some(ref handle) = self.app_handle {
            handle.hide();
        }
        self.evict_hidden_memory();
    }

    /// Invoked by Rune's `on_rest`, `on_active_trim`, and `on_memory_warning` hooks.
    pub(crate) fn trim_memory(&mut self, aggressive: bool) -> bool {
        if !self.visible || aggressive {
            self.evict_hidden_memory();
            return false;
        }
        if self.thumbs.len() > MAX_CACHED_THUMBS {
            let keep: HashSet<ContentHash> =
                self.items.iter().filter_map(|it| it.thumb_hash).collect();
            self.thumbs.retain(|k, _| keep.contains(k));
        }
        if self.app_icons.len() > MAX_CACHED_ICONS {
            let keep: HashSet<ContentHash> =
                self.items.iter().filter_map(|it| it.icon_hash).collect();
            self.app_icons.retain(|k, _| keep.contains(k));
        }
        self.highlighter.shrink_idle();
        if let Some(ref worker) = self.worker {
            worker.send(WorkerCommand::TrimMemory);
        }
        false
    }

    /// Resets selection and horizontal scroll to the newest matching clip and triggers a fresh
    /// query whenever the search text changes or is cleared.
    pub(crate) fn on_search_changed(&mut self, tx: &mut Tx) {
        self.selected_idx = 0;
        self.pending_scroll_reset = true;
        tx.scroll_to_instant("strip", 0.0, 0.0);
        self.request_query();
    }

    /// Clears the search box and returns immediately to the latest clips.
    pub(crate) fn clear_search(&mut self, tx: &mut Tx) {
        self.search_edit = TextEdit::new("");
        self.on_search_changed(tx);
    }

    /// Enqueues a debounced latest-wins search query to [`ShelfWorker`].
    pub(crate) fn request_query(&mut self) {
        self.search_request_id = self.search_request_id.wrapping_add(1);
        let raw_query = self.search_edit.text.clone();
        self.last_queried_text.clone_from(&raw_query);
        self.last_queried_filter = self.active_filter;
        if let Some(ref worker) = self.worker {
            worker.send(WorkerCommand::Query {
                request_id: self.search_request_id,
                raw_query,
                filter: self.active_filter,
                limit: QUERY_LIMIT,
            });
        }
    }

    /// Selects filter tab and refreshes cards.
    pub(crate) fn set_filter(&mut self, tab: FilterTab, tx: &mut Tx) {
        if self.active_filter != tab {
            self.active_filter = tab;
            self.selected_idx = 0;
            self.pending_scroll_reset = true;
            tx.scroll_to_instant("strip", 0.0, 0.0);
            tx.haptic(Haptic::Selection);
            self.request_query();
        }
    }

    /// Returns the currently highlighted card if any.
    #[must_use]
    pub(crate) fn selected_item(&self) -> Option<&CardItem> {
        self.items.get(self.selected_idx)
    }

    /// Moves horizontal selection left or right and reveals the card inside `"strip"`.
    pub(crate) fn move_selection(&mut self, delta: isize, tx: &mut Tx) {
        if self.items.is_empty() {
            return;
        }
        let max_idx = self.items.len() - 1;
        let next = if delta < 0 {
            self.selected_idx.saturating_sub(delta.unsigned_abs())
        } else {
            (self.selected_idx + delta.unsigned_abs()).min(max_idx)
        };
        if next != self.selected_idx {
            self.selected_idx = next;
            self.reset_preview_payload();
            if let Some(item) = self.items.get(next) {
                tx.scroll_into_view_in("strip", item.id_key.as_str());
                if self.preview_open
                    && let Some(ref worker) = self.worker
                {
                    worker.send(WorkerCommand::LoadFullPreview { id: item.id });
                }
            }
            tx.haptic(Haptic::Selection);
        }
    }

    /// Initiates paste-back for `idx` (closing the shelf immediately for instant feel).
    pub(crate) fn paste_index(&mut self, idx: usize, plain_only: bool, tx: &mut Tx) {
        let Some(id) = self.items.get(idx).map(|it| it.id) else {
            return;
        };
        self.paste_item_id(id, plain_only, tx);
    }

    /// Initiates paste-back for a specific [`ItemId`].
    pub(crate) fn paste_item_id(&mut self, id: ItemId, plain_only: bool, tx: &mut Tx) {
        let target_pid = self.previous_app_pid;
        tx.haptic(Haptic::Impact(ImpactStrength::Light));
        self.hide_shelf(tx);
        if let Some(ref worker) = self.worker {
            worker.send(WorkerCommand::PreparePaste {
                id,
                plain_only,
                target_pid,
            });
        }
    }

    /// Toggles Saved / Starred (`⌘S`) on the selected card.
    pub(crate) fn toggle_saved_selected(&mut self, tx: &mut Tx) {
        let Some(item) = self.items.get_mut(self.selected_idx) else {
            return;
        };
        let next_saved = !item.is_saved;
        item.is_saved = next_saved;
        let id = item.id;
        tx.haptic(Haptic::Selection);
        if let Some(ref worker) = self.worker {
            worker.send(WorkerCommand::ToggleSaved {
                id,
                saved: next_saved,
            });
        }
    }

    /// Deletes (tombstones) the selected card (`⌘⌫`).
    pub(crate) fn delete_selected(&mut self, tx: &mut Tx) {
        if self.selected_idx >= self.items.len() {
            return;
        }
        let removed = self.items.remove(self.selected_idx);
        if self.selected_idx >= self.items.len() && !self.items.is_empty() {
            self.selected_idx = self.items.len() - 1;
        }
        tx.haptic(Haptic::Impact(ImpactStrength::Light));
        if let Some(ref worker) = self.worker {
            worker.send(WorkerCommand::DeleteItem { id: removed.id });
        }
    }

    /// Closes the quick preview overlay and releases any full preview payload.
    pub(crate) fn close_preview(&mut self) {
        self.preview_open = false;
        self.reset_preview_payload();
    }

    /// Toggles the `Space` quick-preview overlay for the selected card.
    pub(crate) fn toggle_preview(&mut self, tx: &mut Tx) {
        if self.items.is_empty() {
            return;
        }
        if self.preview_open {
            self.close_preview();
            tx.haptic(Haptic::Selection);
            return;
        }
        self.preview_open = true;
        self.settings_open = false;
        self.reset_preview_payload();
        tx.haptic(Haptic::Selection);
        if let Some((id, preview, spans_dark, spans_light)) = self.selected_item().map(|item| {
            (
                item.id,
                item.body_preview.clone(),
                item.code_spans_dark.clone(),
                item.code_spans_light.clone(),
            )
        }) {
            self.preview_full_text = Some(preview);
            self.preview_spans_dark = spans_dark;
            self.preview_spans_light = spans_light;
            if let Some(ref worker) = self.worker {
                worker.send(WorkerCommand::LoadFullPreview { id });
            }
        }
    }

    /// Handles window-level keyboard shortcuts before they hit the search text field.
    pub(crate) fn handle_key_capture(&mut self, ev: &KeyEvent, tx: &mut Tx) -> bool {
        if ev.key == Key::Escape {
            if self.preview_open {
                self.close_preview();
                return true;
            }
            if self.settings_open {
                self.settings_open = false;
                return true;
            }
            if !self.search_edit.text.is_empty() {
                self.clear_search(tx);
                return true;
            }
            if self.active_filter != FilterTab::All {
                self.set_filter(FilterTab::All, tx);
                return true;
            }
            self.hide_shelf(tx);
            return true;
        }

        if ev.is_command(',') {
            self.settings_open = !self.settings_open;
            self.close_preview();
            if self.settings_open
                && let Some(ref worker) = self.worker
            {
                worker.send(WorkerCommand::RefreshStatus);
            }
            return true;
        }

        if self.settings_open {
            return false;
        }

        if ev.key == Key::Enter {
            self.paste_index(self.selected_idx, ev.mods.shift, tx);
            return true;
        }

        if ev.key == Key::Left && (self.search_edit.text.is_empty() || ev.mods.alt || ev.mods.cmd) {
            self.move_selection(-1, tx);
            return true;
        }
        if ev.key == Key::Right && (self.search_edit.text.is_empty() || ev.mods.alt || ev.mods.cmd)
        {
            self.move_selection(1, tx);
            return true;
        }
        if ev.key == Key::Tab {
            let next = if ev.mods.shift {
                self.active_filter.prev()
            } else {
                self.active_filter.next()
            };
            self.set_filter(next, tx);
            return true;
        }
        if ev.is_command('s') {
            self.toggle_saved_selected(tx);
            return true;
        }
        if ev.key == Key::Backspace && ev.mods.cmd {
            if !ev.mods.shift && !self.search_edit.text.is_empty() {
                // Match macOS text-field expectation: ⌘⌫ clears an active search back to latest
                // clips instead of deleting a history item. Use ⌘⌫ on an empty search (or ⌘⇧⌫)
                // to delete the selected clip.
                self.clear_search(tx);
            } else {
                self.delete_selected(tx);
            }
            return true;
        }
        if let Key::Command(ch) = ev.key
            && let Some(idx) = command_slot_index(ch)
        {
            self.paste_index(idx, ev.mods.shift, tx);
            return true;
        }
        if matches!(&ev.key, Key::Text(t) if t == " ")
            && !ev.mods.cmd
            && (self.search_edit.text.is_empty() || self.preview_open)
        {
            self.toggle_preview(tx);
            return true;
        }

        false
    }

    fn reset_preview_payload(&mut self) {
        self.preview_full_text = None;
        self.preview_spans_dark = Rc::from([]);
        self.preview_spans_light = Rc::from([]);
        self.preview_image = None;
    }

    fn load_images_into_cache(
        &mut self,
        thumb_bytes: HashMap<ContentHash, Arc<[u8]>>,
        icon_bytes: HashMap<ContentHash, Arc<[u8]>>,
    ) {
        let Some(ref cache) = self.image_cache else {
            return;
        };
        if self.thumbs.len() + thumb_bytes.len() > MAX_CACHED_THUMBS {
            self.thumbs.clear();
        }
        for (hash, bytes) in thumb_bytes {
            self.thumbs.entry(hash).or_insert_with(|| cache.load(bytes));
        }
        if self.app_icons.len() + icon_bytes.len() > MAX_CACHED_ICONS {
            self.app_icons.clear();
        }
        for (hash, bytes) in icon_bytes {
            self.app_icons
                .entry(hash)
                .or_insert_with(|| cache.load(bytes));
        }
    }

    fn evict_hidden_memory(&mut self) {
        self.thumbs.clear();
        self.thumbs.shrink_to_fit();
        self.app_icons.clear();
        self.app_icons.shrink_to_fit();
        self.reset_preview_payload();
        self.highlighter.shrink_idle();
        if let Some(ref worker) = self.worker {
            worker.send(WorkerCommand::TrimMemory);
        }
    }

    fn position_on_active_display(&self) {
        let Some(ref handle) = self.app_handle else {
            return;
        };
        #[cfg(target_os = "macos")]
        {
            use shelf_platform::DisplayGeometryBackend;
            let bounds = shelf_platform::MacDisplayGeometry.active_shelf_bounds(SHELF_HEIGHT);
            handle.place(
                DisplayTarget::Primary,
                OverlayPlacement::Rect {
                    x: bounds.x,
                    y: bounds.y,
                    width: bounds.width.max(900.0),
                    height: SHELF_HEIGHT,
                },
            );
        }
        #[cfg(target_os = "linux")]
        {
            use shelf_platform::DisplayGeometryBackend;
            let bounds = shelf_platform::LinuxDisplayGeometry.active_shelf_bounds(SHELF_HEIGHT);
            handle.place(
                DisplayTarget::Primary,
                OverlayPlacement::Rect {
                    x: bounds.x,
                    y: bounds.y,
                    width: bounds.width.max(900.0),
                    height: SHELF_HEIGHT,
                },
            );
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (handle, DisplayTarget::Primary, SHELF_HEIGHT);
            let _ = OverlayPlacement::FullScreen;
        }
    }
}

/// Maps `⌘1`–`⌘9` and shifted `⌘⇧1`–`⌘⇧9` (US and UK/Irish ISO layouts) to card slot `0..9`.
pub(crate) const fn command_slot_index(ch: char) -> Option<usize> {
    match ch {
        '1' | '!' => Some(0),
        '2' | '@' | '"' => Some(1),
        '3' | '#' | '£' => Some(2),
        '4' | '$' => Some(3),
        '5' | '%' => Some(4),
        '6' | '^' => Some(5),
        '7' | '&' => Some(6),
        '8' | '*' => Some(7),
        '9' | '(' => Some(8),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn linux_clipboard() -> &'static shelf_platform::LinuxClipboard {
    static CLIP: std::sync::OnceLock<shelf_platform::LinuxClipboard> = std::sync::OnceLock::new();
    CLIP.get_or_init(shelf_platform::LinuxClipboard::new)
}

#[cfg(target_os = "macos")]
fn read_live_clipboard_on_main_thread() -> Option<shelf_platform::ClipboardSnapshot> {
    use shelf_platform::ClipboardBackend;
    shelf_platform::MacClipboard::general().read_snapshot().ok()
}

#[cfg(target_os = "linux")]
fn read_live_clipboard_on_main_thread() -> Option<shelf_platform::ClipboardSnapshot> {
    use shelf_platform::ClipboardBackend;
    linux_clipboard().read_snapshot().ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn read_live_clipboard_on_main_thread() -> Option<shelf_platform::ClipboardSnapshot> {
    None
}

#[cfg(target_os = "macos")]
fn frontmost_pid_on_main_thread() -> Option<i32> {
    use shelf_platform::ActiveAppBackend;
    let me = i32::try_from(std::process::id()).unwrap_or(-1);
    shelf_platform::MacWorkspace
        .frontmost_app()
        .filter(|app| app.pid != me)
        .map(|app| app.pid)
}

#[cfg(target_os = "linux")]
fn frontmost_pid_on_main_thread() -> Option<i32> {
    use shelf_platform::ActiveAppBackend;
    let me = i32::try_from(std::process::id()).unwrap_or(-1);
    shelf_platform::LinuxWorkspace
        .frontmost_app()
        .filter(|app| app.pid > 0 && app.pid != me)
        .map(|app| app.pid)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn frontmost_pid_on_main_thread() -> Option<i32> {
    None
}

#[cfg(target_os = "macos")]
fn write_pasteboard_and_activate_on_main_thread(
    reps: &[shelf_platform::ClipboardRepresentation],
    target_pid: Option<i32>,
) -> bool {
    use shelf_platform::{ActiveAppBackend, ClipboardBackend};
    let cb = shelf_platform::MacClipboard::general();
    if cb.write_representations(reps, true).is_err() {
        return false;
    }
    if let Some(pid) = target_pid
        && frontmost_pid_on_main_thread() != Some(pid)
    {
        drop(shelf_platform::MacWorkspace.activate_pid(pid));
    }
    true
}

#[cfg(target_os = "linux")]
fn write_pasteboard_and_activate_on_main_thread(
    reps: &[shelf_platform::ClipboardRepresentation],
    target_pid: Option<i32>,
) -> bool {
    use shelf_platform::{ActiveAppBackend, ClipboardBackend};
    if linux_clipboard().write_representations(reps, true).is_err() {
        return false;
    }
    if let Some(pid) = target_pid
        && frontmost_pid_on_main_thread() != Some(pid)
    {
        drop(shelf_platform::LinuxWorkspace.activate_pid(pid));
    }
    true
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn write_pasteboard_and_activate_on_main_thread(
    _reps: &[shelf_platform::ClipboardRepresentation],
    _target_pid: Option<i32>,
) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn send_paste_shortcut_on_main_thread() -> Option<shelf_platform::PasteOutcome> {
    use shelf_platform::PasteInjectorBackend;
    shelf_platform::MacPasteInjector.send_paste_shortcut().ok()
}

#[cfg(target_os = "linux")]
fn send_paste_shortcut_on_main_thread() -> Option<shelf_platform::PasteOutcome> {
    use shelf_platform::PasteInjectorBackend;
    shelf_platform::LinuxPasteInjector
        .send_paste_shortcut()
        .ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn send_paste_shortcut_on_main_thread() -> Option<shelf_platform::PasteOutcome> {
    None
}

fn trace_lifecycle(msg: &str) {
    if std::env::var_os("SHELF_DEBUG_LIFECYCLE").is_some() {
        eprintln!("shelf-desktop[{}]: {msg}", SystemClock.now_unix_ms());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_loss_grace_and_toggle_debounce_prevent_wayland_flash_hide() {
        let mut state = ShelfState::headless_base();
        state.visible = false;
        let mut tx = Tx::default();

        // First toggle opens the shelf.
        state.toggle_shelf_at(Some("tok".into()), 10_000, &mut tx);
        assert!(state.visible);

        // Duplicate toggle burst within debounce window (< 200 ms) must not immediately hide it.
        state.toggle_shelf_at(None, 10_050, &mut tx);
        assert!(state.visible);

        // Focus loss before ever receiving focus must not hide the shelf.
        state.handle_focus_change_at(false, 10_100, &mut tx);
        assert!(state.visible);

        // Focus gain followed by an immediate shortcut-release blur within grace window must not hide.
        state.handle_focus_change_at(true, 10_120, &mut tx);
        state.handle_focus_change_at(false, 10_140, &mut tx);
        assert!(state.visible);

        // Genuine focus loss after the grace window hides the shelf cleanly.
        state.handle_focus_change_at(false, 10_000 + FOCUS_HIDE_GRACE_MS + 10, &mut tx);
        assert!(!state.visible);

        // Subsequent explicit toggle after debounce opens again.
        state.toggle_shelf_at(None, 11_000, &mut tx);
        assert!(state.visible);
    }

    #[test]
    fn command_slot_handles_digits_and_shifted_us_uk_symbols() {
        assert_eq!(command_slot_index('1'), Some(0));
        assert_eq!(command_slot_index('!'), Some(0));
        assert_eq!(command_slot_index('3'), Some(2));
        assert_eq!(command_slot_index('#'), Some(2));
        assert_eq!(command_slot_index('£'), Some(2));
        assert_eq!(command_slot_index('9'), Some(8));
        assert_eq!(command_slot_index('('), Some(8));
        assert_eq!(command_slot_index('0'), None);
        assert_eq!(command_slot_index('s'), None);
    }

    #[test]
    fn search_clear_and_fresh_open_reset_selection_filter_and_query_state() {
        let mut state = crate::fixtures::scene_default();
        let initial_len = state.items.len();
        state.active_filter = FilterTab::Code;
        state.selected_idx = 3;
        state.search_edit = TextEdit::new("rust");

        let mut tx = Tx::default();
        // ⌘⌫ while search is non-empty clears the search instead of deleting a clip.
        let cmd_bs = KeyEvent {
            key: Key::Backspace,
            mods: rune::Mods {
                cmd: true,
                ..rune::Mods::default()
            },
        };
        assert!(state.handle_key_capture(&cmd_bs, &mut tx));
        assert!(state.search_edit.text.is_empty());
        assert_eq!(state.selected_idx, 0);
        assert_eq!(state.items.len(), initial_len);
        assert!(state.pending_scroll_reset);
        assert_eq!(state.last_queried_text, "");

        // Fresh show_shelf resets filter, search, and selection back to latest.
        state.active_filter = FilterTab::Images;
        state.search_edit = TextEdit::new("screenshot");
        state.selected_idx = 2;
        state.show_shelf(&mut tx);
        assert_eq!(state.active_filter, FilterTab::All);
        assert!(state.search_edit.text.is_empty());
        assert_eq!(state.selected_idx, 0);
        assert!(state.pending_scroll_reset);
    }
}
