//! Dedicated background worker thread for `shelf-desktop`.
//!
//! Owns `ShelfStore`, `IpcListener` (`shelf.sock`), and Zstd/WebP disk I/O so the Metal UI thread
//! never blocks on SQLite queries, compression, or thumbnail generation. Never calls AppKit APIs
//! (`NSPasteboard` runs strictly on the main thread via Rune's `on_clipboard_change`). Strictly
//! joins on `Drop`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use rune::Waker;
use shelf_cli::ipc::{IpcListener, ShelfNotifyEvent};
use shelf_core::{AgentPolicy, Clock, ParsedQuery, SystemClock};
use shelf_platform::{ClipboardSnapshot, PasteInjectorBackend};
use shelf_protocol::{
    ClipItem, ContentHash, ContentKind, DeviceId, FetchState, ItemDetails, ItemId,
};
use shelf_store::{
    IngestOptions, IngestOutcome, IngestSourceApp, RawRepresentation, ShelfStore, StoreConfig,
    StoreStats, ingest_clipboard_items,
};
use shelf_sync::MAX_FETCH_BLOB_BYTES;

use crate::model::FilterTab;
use crate::sync_bridge::SyncBridge;

/// Poll interval for draining `shelf.sock` (low latency for `shelf toggle`, < 0.01% idle CPU).
const POLL_INTERVAL: Duration = Duration::from_millis(30);
/// Non-blocking focus-transfer retry interval for `⌘V` paste injection (milliseconds).
const PASTE_TICK_INTERVAL_MS: u64 = 20;
/// Number of idle ticks (~60 s at 30 ms) before triggering SQLite memory trimming.
const IDLE_TRIM_TICKS: u64 = 2_000;
/// Ticks between fallback DB stat probes (~1 s at 30 ms) when `shelf watch` owns `shelf.sock`.
const FALLBACK_STATS_TICKS: u64 = 33;
/// Maximum decompressed text bytes read for `Space` quick preview (prevents unbounded RAM spikes).
const MAX_PREVIEW_TEXT_BYTES: usize = 64 * 1024;
/// Maximum raw image bytes read for `Space` image quick preview (falls back to WebP thumb above).
const MAX_PREVIEW_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum number of image thumbnails eagerly preloaded per query (keeps peak RGBA RAM low).
const MAX_PRELOAD_THUMBS: usize = 20;
/// Maximum number of app icons eagerly preloaded per query.
const MAX_PRELOAD_ICONS: usize = 24;

/// Requests sent from the UI thread to the background [`ShelfWorker`].
#[derive(Debug)]
pub(crate) enum WorkerCommand {
    /// Run an FTS5/filter query and preload compact WebP thumbs + app icons for returned cards.
    Query {
        request_id: u64,
        raw_query: String,
        filter: FilterTab,
        limit: usize,
    },
    /// Ingest a raw clipboard snapshot captured on the main AppKit thread.
    IngestSnapshot(ClipboardSnapshot),
    /// Load full representations of `id` from `BlobStore` so the main thread can write them back
    /// to `NSPasteboard` and schedule `⌘V`.
    PreparePaste {
        id: ItemId,
        plain_only: bool,
        target_pid: Option<i32>,
    },
    /// Arm a 20 ms timer in the worker to wake the main thread (even while hidden) for verifying
    /// target-app focus before `CGEventPost` `⌘V`.
    SchedulePasteTick,
    /// Toggle `is_saved` on `id`.
    ToggleSaved { id: ItemId, saved: bool },
    /// Soft-delete (tombstone) `id`.
    DeleteItem { id: ItemId },
    /// Pull a large clip that is still on another device (progress via [`WorkerEvent::FetchUpdate`]).
    #[expect(
        dead_code,
        reason = "contract for the large-item states; the UI wires it next"
    )]
    StartFetch { id: ItemId },
    /// Stop pulling `id`.
    #[expect(
        dead_code,
        reason = "contract for the large-item states; the UI wires it next"
    )]
    CancelFetch { id: ItemId },
    /// Load bounded text or image bytes for the `Space` quick preview panel.
    LoadFullPreview { id: ItemId },
    /// Persist updated [`AgentPolicy`] into `settings`.
    UpdateAgentPolicy(AgentPolicy),
    /// Refresh status metrics (Accessibility, store stats, Login Item, policy, IPC state).
    RefreshStatus,
    /// Release SQLite scratch pages (`PRAGMA shrink_memory` + passive WAL checkpoint).
    TrimMemory,
    /// Gracefully exit the worker loop.
    Shutdown,
}

/// Responses pushed from [`ShelfWorker`] back to the UI thread.
#[derive(Debug)]
pub(crate) enum WorkerEvent {
    QueryResult {
        request_id: u64,
        items: Vec<ClipItem>,
        total_active: u64,
        now_ms: u64,
        /// Raw WebP bytes keyed by `ContentHash` for card thumbnails and app icons.
        thumb_bytes: HashMap<ContentHash, Arc<[u8]>>,
        icon_bytes: HashMap<ContentHash, Arc<[u8]>>,
    },
    /// Signals the UI to refresh its current query (after live capture or `shelf.sock` IPC event).
    StoreMutated,
    /// Signals the UI to toggle shelf visibility (received via `shelf toggle` over `shelf.sock`),
    /// optionally carrying a Wayland/X11 activation token for compositor-authorized focus.
    ToggleRequested { activation_token: Option<String> },
    /// Representations fetched from `BlobStore`, ready for main-thread pasteboard write + `⌘V`.
    PasteReady {
        reps: Vec<shelf_platform::ClipboardRepresentation>,
        target_pid: Option<i32>,
    },
    /// Wakes main thread after `PASTE_TICK_INTERVAL` to complete deferred `CGEventPost` `⌘V`.
    PasteTick,
    /// Bounded decoded text for quick preview.
    FullTextPreviewLoaded { id: ItemId, text: String },
    /// Decodable image bytes (full PNG/JPEG/WebP or fallback thumb) for quick preview.
    FullImagePreviewLoaded { id: ItemId, bytes: Arc<[u8]> },
    /// Status and policy snapshot for the Settings drawer.
    StatusUpdated {
        stats: StoreStats,
        agent_policy: AgentPolicy,
        accessibility_granted: bool,
        login_item_enabled: bool,
        ipc_listening: bool,
        sync_peer_count: usize,
        sync_active: bool,
    },
    /// Progress or outcome of pulling a large clip from another device.
    #[expect(
        dead_code,
        reason = "contract for the large-item states; the UI wires it next"
    )]
    FetchUpdate { id: ItemId, state: FetchState },
    /// Fatal worker initialisation error surfaced clearly in the UI.
    FatalError(String),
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
    #[expect(
        clippy::disallowed_methods,
        reason = "home(spawn): ShelfWorker owns and cleanly joins its single background thread on Drop"
    )]
    pub(crate) fn spawn(data_dir: PathBuf, device_id: DeviceId) -> std::io::Result<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCommand>();
        let (ev_tx, ev_rx) = mpsc::channel::<WorkerEvent>();
        let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
        let waker_bg = Arc::clone(&waker);

        let handle = std::thread::Builder::new()
            .name("shelf-worker".into())
            .spawn(move || {
                run_worker(data_dir, device_id, cmd_rx, ev_tx, waker_bg);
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

fn wake_ui(waker: &Mutex<Option<Waker>>) {
    let slot = waker
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(w) = slot.as_ref() {
        w();
    }
}

fn send_event(ev_tx: &Sender<WorkerEvent>, waker: &Mutex<Option<Waker>>, ev: WorkerEvent) {
    if ev_tx.send(ev).is_ok() {
        wake_ui(waker);
    }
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

fn run_worker(
    data_dir: PathBuf,
    device_id: DeviceId,
    cmd_rx: Receiver<WorkerCommand>,
    ev_tx: Sender<WorkerEvent>,
    waker: Arc<Mutex<Option<Waker>>>,
) {
    let mut store = match ShelfStore::open(&StoreConfig::new(data_dir.clone()), device_id.clone()) {
        Ok(s) => s,
        Err(err) => {
            send_event(
                &ev_tx,
                &waker,
                WorkerEvent::FatalError(format!("Failed to open Shelf database: {err}")),
            );
            return;
        }
    };
    let ipc = match IpcListener::bind(&data_dir) {
        Ok(listener) => Some(listener),
        Err(err) => {
            eprintln!("shelf-desktop: IPC socket already owned ({err}); falling back to DB watch");
            None
        }
    };
    let ipc_listening = ipc.is_some();
    let clock = SystemClock;
    let mut idle_ticks: u64 = 0;
    let mut paste_deadline_ms: Option<u64> = None;
    let mut last_seen_stats_sig: Option<(u64, u64)> = store
        .stats()
        .ok()
        .map(|s| (s.active_items, s.tombstoned_items));
    let mut sync: Option<SyncBridge> = None;

    reconcile_sync_runtime(&store, &data_dir, &device_id, &ev_tx, &waker, &mut sync);

    // Emit initial status & login-item state off the UI thread.
    emit_status(&store, ipc_listening, sync.is_some(), &ev_tx, &waker);

    loop {
        let wait = match paste_deadline_ms {
            Some(deadline_ms) => {
                Duration::from_millis(deadline_ms.saturating_sub(clock.now_unix_ms()))
                    .min(POLL_INTERVAL)
            }
            None => POLL_INTERVAL,
        };

        match cmd_rx.recv_timeout(wait) {
            Ok(WorkerCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                if let Some(mut sb) = sync.take() {
                    sb.shutdown();
                }
                drop(store.trim_memory());
                break;
            }
            Ok(WorkerCommand::SchedulePasteTick) => {
                paste_deadline_ms =
                    Some(clock.now_unix_ms().saturating_add(PASTE_TICK_INTERVAL_MS));
            }
            Ok(cmd) => {
                idle_ticks = 0;
                handle_command(
                    cmd,
                    &mut store,
                    &data_dir,
                    ipc_listening,
                    &device_id,
                    &clock,
                    &ev_tx,
                    &waker,
                    &mut sync,
                );
            }
            Err(RecvTimeoutError::Timeout) => {
                // 1. Fire deferred paste focus-check tick if due.
                if let Some(deadline_ms) = paste_deadline_ms
                    && clock.now_unix_ms() >= deadline_ms
                {
                    paste_deadline_ms = None;
                    send_event(&ev_tx, &waker, WorkerEvent::PasteTick);
                    continue;
                }

                // 2. Drain same-user `shelf.sock` IPC notifications from CLI / MCP agents.
                if let Some(ref listener) = ipc {
                    let events = listener.drain_events();
                    if !events.is_empty() {
                        idle_ticks = 0;
                        let mut toggled = false;
                        let mut toggle_token: Option<String> = None;
                        let mut mutated = false;
                        let mut sync_updated = false;
                        for ev in events {
                            match ev {
                                ShelfNotifyEvent::ToggleShelf { activation_token } => {
                                    toggled = true;
                                    if activation_token.is_some() {
                                        toggle_token = activation_token;
                                    }
                                }
                                ShelfNotifyEvent::SyncUpdated => {
                                    sync_updated = true;
                                    mutated = true;
                                }
                                _ => mutated = true,
                            }
                        }
                        if sync_updated {
                            reconcile_sync_runtime(
                                &store, &data_dir, &device_id, &ev_tx, &waker, &mut sync,
                            );
                            emit_status(&store, ipc_listening, sync.is_some(), &ev_tx, &waker);
                        }
                        if toggled {
                            send_event(
                                &ev_tx,
                                &waker,
                                WorkerEvent::ToggleRequested {
                                    activation_token: toggle_token,
                                },
                            );
                        }
                        if mutated {
                            send_event(&ev_tx, &waker, WorkerEvent::StoreMutated);
                        }
                    }
                } else if idle_ticks.is_multiple_of(FALLBACK_STATS_TICKS) {
                    // When `shelf watch` owns `shelf.sock`, lightly check stats (~1 s) so agent
                    // mutations still show up automatically in Shelf.app.
                    let sig = store
                        .stats()
                        .ok()
                        .map(|s| (s.active_items, s.tombstoned_items));
                    if sig.is_some() && sig != last_seen_stats_sig {
                        last_seen_stats_sig = sig;
                        send_event(&ev_tx, &waker, WorkerEvent::StoreMutated);
                    }
                }

                // 3. Periodic idle SQLite memory trim (~60 s).
                idle_ticks += 1;
                if idle_ticks == IDLE_TRIM_TICKS {
                    drop(store.trim_memory());
                }
            }
        }
    }
}

fn reconcile_sync_runtime(
    store: &ShelfStore,
    data_dir: &std::path::Path,
    device_id: &DeviceId,
    ev_tx: &Sender<WorkerEvent>,
    waker: &Arc<Mutex<Option<Waker>>>,
    sync: &mut Option<SyncBridge>,
) {
    let active_peers = store.list_sync_peers(false).map_or(0, |list| list.len());
    if active_peers > 0 && sync.is_none() {
        let tx_cb = ev_tx.clone();
        let waker_cb = Arc::clone(waker);
        let on_mutation = Arc::new(move || {
            send_event(&tx_cb, &waker_cb, WorkerEvent::StoreMutated);
        });
        let tx_fetch = ev_tx.clone();
        let waker_fetch = Arc::clone(waker);
        let on_fetch = Arc::new(move |id, state| {
            send_event(
                &tx_fetch,
                &waker_fetch,
                WorkerEvent::FetchUpdate { id, state },
            );
        });
        match SyncBridge::start(
            data_dir.to_path_buf(),
            device_id.clone(),
            on_mutation,
            on_fetch,
        ) {
            Ok(bridge) => {
                *sync = Some(bridge);
            }
            Err(err) => {
                eprintln!("shelf-desktop: could not start sync node ({err})");
            }
        }
    } else if active_peers == 0
        && let Some(mut bridge) = sync.take()
    {
        bridge.shutdown();
    }
}

fn load_blob_or_lazy_fetch(
    store: &ShelfStore,
    sync: Option<&SyncBridge>,
    hash: ContentHash,
    max_bytes: u64,
) -> Option<Vec<u8>> {
    if let Ok(Some(bytes)) = store.blobs().get_blob(hash) {
        return Some(bytes);
    }
    if let Some(sb) = sync
        && sb.fetch_blob(hash, max_bytes)
        && let Ok(Some(bytes)) = store.blobs().get_blob(hash)
    {
        return Some(bytes);
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn handle_command(
    cmd: WorkerCommand,
    store: &mut ShelfStore,
    data_dir: &std::path::Path,
    ipc_listening: bool,
    device_id: &DeviceId,
    clock: &dyn Clock,
    ev_tx: &Sender<WorkerEvent>,
    waker: &Arc<Mutex<Option<Waker>>>,
    sync: &mut Option<SyncBridge>,
) {
    match cmd {
        WorkerCommand::Query {
            request_id,
            raw_query,
            filter,
            limit,
        } => {
            let mut parsed = ParsedQuery::parse(&raw_query);
            if filter == FilterTab::Saved {
                parsed.saved_only = true;
            } else if parsed.kind.is_none() {
                parsed.kind = filter.content_kind();
            }
            if let Ok(page) = store.search(&parsed, limit, 0) {
                let mut thumb_bytes = HashMap::new();
                let mut icon_bytes = HashMap::new();

                for item in &page.items {
                    if thumb_bytes.len() < MAX_PRELOAD_THUMBS
                        && let Some(th) = match &item.details {
                            ItemDetails::Image(m) => m.thumb_hash,
                            ItemDetails::File(m) => m.thumb_hash,
                            _ => None,
                        }
                        && !thumb_bytes.contains_key(&th)
                        && let Ok(Some(bytes)) = store.blobs().get_thumb(th)
                    {
                        thumb_bytes.insert(th, Arc::<[u8]>::from(bytes));
                    }
                    if icon_bytes.len() < MAX_PRELOAD_ICONS
                        && let Some(ih) = item.source_app.as_ref().and_then(|a| a.icon_hash)
                        && !icon_bytes.contains_key(&ih)
                        && let Ok(Some(bytes)) = store.blobs().get_thumb(ih)
                    {
                        icon_bytes.insert(ih, Arc::<[u8]>::from(bytes));
                    }
                }

                send_event(
                    ev_tx,
                    waker,
                    WorkerEvent::QueryResult {
                        request_id,
                        items: page.items,
                        total_active: store.count_items(None).unwrap_or(0),
                        now_ms: clock.now_unix_ms(),
                        thumb_bytes,
                        icon_bytes,
                    },
                );
            }
        }
        WorkerCommand::IngestSnapshot(snap) => {
            if snap.is_internal || snap.items.is_empty() {
                return;
            }
            let raw_items: Vec<Vec<RawRepresentation>> = snap
                .items
                .into_iter()
                .map(|item| {
                    item.into_iter()
                        .map(|rep| RawRepresentation {
                            uti: rep.uti,
                            bytes: rep.bytes,
                        })
                        .collect()
                })
                .collect();
            let source_app = snap.source_app.map(|a| IngestSourceApp {
                bundle_id: a.bundle_id,
                name: a.name,
                accent_argb: None,
                icon_png: a.icon_png,
            });
            let privacy = store.load_privacy_policy().unwrap_or_default();
            if let Ok(IngestOutcome::Stored { .. }) = ingest_clipboard_items(
                store,
                &raw_items,
                source_app.as_ref(),
                &privacy,
                device_id,
                clock,
                &IngestOptions::default(),
            ) {
                if let Some(ref sb) = *sync {
                    sb.trigger_sync_now();
                }
                send_event(ev_tx, waker, WorkerEvent::StoreMutated);
            }
        }
        WorkerCommand::PreparePaste {
            id,
            plain_only,
            target_pid,
        } => {
            let Ok(Some(item)) = store.get_item(id) else {
                return;
            };
            let mut reps = Vec::new();
            if plain_only {
                let bytes = item
                    .representations
                    .iter()
                    .find(|r| r.uti == "public.utf8-plain-text" || r.mime == "text/plain")
                    .and_then(|r| {
                        load_blob_or_lazy_fetch(
                            store,
                            sync.as_ref(),
                            r.blob_hash,
                            MAX_FETCH_BLOB_BYTES,
                        )
                    })
                    .unwrap_or_else(|| item.preview_text.as_bytes().to_vec());
                reps.push(shelf_platform::ClipboardRepresentation {
                    uti: "public.utf8-plain-text".to_owned(),
                    bytes,
                });
            } else {
                for rep in &item.representations {
                    if rep.uti == shelf_platform::SHELF_INTERNAL_UTI {
                        continue;
                    }
                    if let Some(bytes) = load_blob_or_lazy_fetch(
                        store,
                        sync.as_ref(),
                        rep.blob_hash,
                        MAX_FETCH_BLOB_BYTES,
                    ) {
                        reps.push(shelf_platform::ClipboardRepresentation {
                            uti: rep.uti.clone(),
                            bytes,
                        });
                    }
                }
                if reps.is_empty() {
                    reps.push(shelf_platform::ClipboardRepresentation {
                        uti: "public.utf8-plain-text".to_owned(),
                        bytes: item.preview_text.as_bytes().to_vec(),
                    });
                }
            }
            send_event(ev_tx, waker, WorkerEvent::PasteReady { reps, target_pid });
        }
        WorkerCommand::ToggleSaved { id, saved } => {
            if store.set_saved(id, saved, clock).is_ok() {
                if let Some(ref sb) = *sync {
                    sb.trigger_sync_now();
                }
                send_event(ev_tx, waker, WorkerEvent::StoreMutated);
            }
        }
        WorkerCommand::DeleteItem { id } => {
            if store.erase_item(id, clock).is_ok() {
                if let Some(ref sb) = *sync {
                    sb.trigger_sync_now();
                }
                send_event(ev_tx, waker, WorkerEvent::StoreMutated);
            }
        }
        WorkerCommand::StartFetch { id } => match sync.as_ref() {
            Some(sb) => sb.start_fetch(id),
            None => send_event(
                ev_tx,
                waker,
                WorkerEvent::FetchUpdate {
                    id,
                    state: FetchState::Offline,
                },
            ),
        },
        WorkerCommand::CancelFetch { id } => {
            if let Some(sb) = sync.as_ref() {
                sb.cancel_fetch(id);
            }
        }
        WorkerCommand::LoadFullPreview { id } => {
            let Ok(Some(item)) = store.get_item(id) else {
                return;
            };
            if item.kind == ContentKind::Image {
                // Prefer full raster image when reasonably sized (<= 8 MiB), lazily pulling from
                // paired peers if needed, else fall back to the pre-rendered WebP thumbnail.
                let full_bytes = item
                    .representations
                    .iter()
                    .find(|r| {
                        matches!(
                            r.mime.as_str(),
                            "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                        ) && r.byte_size <= MAX_PREVIEW_IMAGE_BYTES
                    })
                    .and_then(|r| {
                        load_blob_or_lazy_fetch(
                            store,
                            sync.as_ref(),
                            r.blob_hash,
                            MAX_PREVIEW_IMAGE_BYTES,
                        )
                    })
                    .or_else(|| {
                        if let ItemDetails::Image(ref meta) = item.details {
                            meta.thumb_hash
                                .and_then(|h| store.blobs().get_thumb(h).ok().flatten())
                        } else {
                            None
                        }
                    });
                if let Some(bytes) = full_bytes {
                    send_event(
                        ev_tx,
                        waker,
                        WorkerEvent::FullImagePreviewLoaded {
                            id,
                            bytes: Arc::<[u8]>::from(bytes),
                        },
                    );
                }
                return;
            }

            let full = item
                .representations
                .iter()
                .find(|r| {
                    matches!(
                        r.uti.as_str(),
                        "public.utf8-plain-text"
                            | "public.plain-text"
                            | "public.text"
                            | "public.url"
                            | "public.file-url"
                    )
                })
                .and_then(|r| {
                    let prefix = match store
                        .blobs()
                        .get_blob_prefix(r.blob_hash, MAX_PREVIEW_TEXT_BYTES)
                        .ok()
                        .flatten()
                    {
                        Some(p) => Some(p),
                        None => {
                            if let Some(sb) = sync.as_ref()
                                && sb.fetch_blob(r.blob_hash, MAX_FETCH_BLOB_BYTES)
                            {
                                store
                                    .blobs()
                                    .get_blob_prefix(r.blob_hash, MAX_PREVIEW_TEXT_BYTES)
                                    .ok()
                                    .flatten()
                            } else {
                                None
                            }
                        }
                    };
                    prefix.map(|(b, truncated)| {
                        let mut text = shelf_store::ingest::decode_text(&r.uti, &b);
                        if truncated {
                            text.push_str("\n\n… (preview truncated at 64 KiB)");
                        }
                        text
                    })
                })
                .unwrap_or(item.preview_text);
            send_event(
                ev_tx,
                waker,
                WorkerEvent::FullTextPreviewLoaded { id, text: full },
            );
        }
        WorkerCommand::UpdateAgentPolicy(policy) => {
            drop(store.save_agent_policy(&policy));
            emit_status(store, ipc_listening, sync.is_some(), ev_tx, waker);
        }
        WorkerCommand::RefreshStatus => {
            reconcile_sync_runtime(store, data_dir, device_id, ev_tx, waker, sync);
            emit_status(store, ipc_listening, sync.is_some(), ev_tx, waker);
        }
        WorkerCommand::TrimMemory => {
            drop(store.trim_memory());
        }
        WorkerCommand::SchedulePasteTick | WorkerCommand::Shutdown => {}
    }
}

fn emit_status(
    store: &ShelfStore,
    ipc_listening: bool,
    sync_active: bool,
    ev_tx: &Sender<WorkerEvent>,
    waker: &Mutex<Option<Waker>>,
) {
    let Ok(stats) = store.stats() else {
        return;
    };
    let agent_policy = store.load_agent_policy().unwrap_or_default();
    let accessibility_granted = check_accessibility();
    let login_item_enabled = matches!(
        rune::login_item::status(),
        rune::login_item::LoginItemStatus::Enabled
    );
    let sync_peer_count = store.list_sync_peers(false).map_or(0, |list| list.len());
    send_event(
        ev_tx,
        waker,
        WorkerEvent::StatusUpdated {
            stats,
            agent_policy,
            accessibility_granted,
            login_item_enabled,
            ipc_listening,
            sync_peer_count,
            sync_active,
        },
    );
}
