//! Single-thread Tokio runtime bridge owning Shelf's sovereign [`SyncNode`] inside `shelf-desktop`.
//!
//! Only spawned when at least one active paired peer exists in `sync_peers`, keeping sync RAM and
//! CPU overhead strictly zero for local-only installations. Coalesces rapid `SyncNow` nudges, runs
//! fetches concurrently without blocking `Shutdown`, and joins cleanly on `Drop`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use shelf_protocol::{FetchState, ItemId};
use shelf_sync::{FetchCallback, SyncNode, SyncNodeConfig};
use tokio::sync::{Notify, mpsc as async_mpsc, watch};

/// How often a fetch the user asked for is tried again while the other device is away.
const OFFLINE_RETRY: Duration = Duration::from_secs(5);

enum SyncRequest {
    SyncNow,
    StartFetch(ItemId),
    CancelFetch(ItemId),
    Shutdown,
}

/// Owned handle to Shelf's embedded P2P sync thread.
pub(crate) struct SyncBridge {
    tx: async_mpsc::UnboundedSender<SyncRequest>,
    alive: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for SyncBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncBridge")
            .field("running", &self.is_alive())
            .finish_non_exhaustive()
    }
}

struct AliveGuard(Arc<AtomicBool>);

impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl SyncBridge {
    /// Spawns the named `shelf-sync` thread running a single-threaded Tokio runtime hosting a
    /// [`SyncNode`] with this `cfg`. Returns immediately without blocking the caller on Iroh
    /// endpoint binding so `ShelfWorker` and desktop shortcuts stay responsive even under load.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(spawn): SyncBridge owns and cleanly joins its single shelf-sync thread on Drop"
    )]
    pub(crate) fn start(
        cfg: SyncNodeConfig,
        on_fetch_update: FetchCallback,
    ) -> Result<Self, String> {
        let (tx, rx) = async_mpsc::unbounded_channel::<SyncRequest>();
        let alive = Arc::new(AtomicBool::new(true));
        let thread_alive = Arc::clone(&alive);

        let handle = std::thread::Builder::new()
            .name("shelf-sync".into())
            .spawn(move || {
                let _guard = AliveGuard(thread_alive);
                run_sync_thread(cfg, on_fetch_update, rx);
            })
            .map_err(|e| format!("failed to spawn shelf-sync thread: {e}"))?;

        Ok(Self {
            tx,
            alive,
            thread: Some(handle),
        })
    }

    /// Returns `true` while the background `shelf-sync` thread is starting or running.
    pub(crate) fn is_alive(&self) -> bool {
        self.thread.is_some() && self.alive.load(Ordering::Acquire)
    }

    /// Non-blockingly nudges the background [`SyncNode`] to push newly captured local ops right
    /// away instead of waiting for the next periodic tick.
    pub(crate) fn trigger_sync_now(&self) {
        drop(self.tx.send(SyncRequest::SyncNow));
    }

    /// Starts pulling everything `id` is missing. Returns at once. Progress and the outcome arrive
    /// through the [`FetchCallback`]. Asking again while a fetch is running does nothing, and
    /// while it waits tries at once.
    ///
    /// [`FetchState::Offline`] is reported once and is not the end: the fetch waits and continues
    /// when the other device is back, until it is cancelled or Shelf quits.
    pub(crate) fn start_fetch(&self, id: ItemId) {
        drop(self.tx.send(SyncRequest::StartFetch(id)));
    }

    /// Cancels a running or waiting fetch, keeping the bytes already here. Its callback hears
    /// nothing: an answer could arrive after the clip was asked for again, and end that fetch.
    pub(crate) fn cancel_fetch(&self, id: ItemId) {
        drop(self.tx.send(SyncRequest::CancelFetch(id)));
    }

    /// Gracefully shuts down [`SyncNode`] (cancelling any in-flight dials immediately) and joins
    /// the `shelf-sync` thread.
    pub(crate) fn shutdown(&mut self) {
        drop(self.tx.send(SyncRequest::Shutdown));
        if let Some(handle) = self.thread.take() {
            drop(handle.join());
        }
    }
}

impl Drop for SyncBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_sync_thread(
    cfg: SyncNodeConfig,
    on_fetch_update: FetchCallback,
    mut rx: async_mpsc::UnboundedReceiver<SyncRequest>,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(4)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("shelf-desktop: could not start sync runtime ({err})");
            return;
        }
    };

    rt.block_on(async move {
        let mut pending_sync = false;
        let mut pending_fetches: Vec<ItemId> = Vec::new();
        let start_fut = SyncNode::start(cfg);
        tokio::pin!(start_fut);
        let node = loop {
            tokio::select! {
                res = &mut start_fut => match res {
                    Ok(n) => break Arc::new(n),
                    Err(err) => {
                        eprintln!("shelf-desktop: could not start sync node ({err})");
                        return;
                    }
                },
                req = rx.recv() => match req {
                    Some(SyncRequest::Shutdown) | None => return,
                    Some(SyncRequest::SyncNow) => pending_sync = true,
                    Some(SyncRequest::StartFetch(id)) => {
                        if !pending_fetches.contains(&id) {
                            pending_fetches.push(id);
                        }
                    }
                    Some(SyncRequest::CancelFetch(id)) => {
                        pending_fetches.retain(|existing| *existing != id);
                    }
                },
            }
        };

        let (stop_tx, stop_rx) = watch::channel(false);
        let sync_notify = Arc::new(Notify::new());

        // Dedicated coalescing task for immediate `SyncNow` nudges so rapid copies merge into a
        // single pass and never block `Shutdown` or a fetch.
        let node_nudge = Arc::clone(&node);
        let notify_nudge = Arc::clone(&sync_notify);
        let mut stop_nudge = stop_rx.clone();
        let nudge_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_nudge.changed() => break,
                    _ = notify_nudge.notified() => {
                        tokio::select! {
                            _ = stop_nudge.changed() => break,
                            _ = node_nudge.sync_now(None) => {}
                        }
                    }
                }
            }
        });

        let mut fetches: HashMap<ItemId, (tokio::task::JoinHandle<()>, Arc<Notify>)> =
            HashMap::new();
        if pending_sync {
            sync_notify.notify_one();
        }
        for id in pending_fetches {
            let node_fetch = Arc::clone(&node);
            let on_update = Arc::clone(&on_fetch_update);
            let again = Arc::new(Notify::new());
            let asked = Arc::clone(&again);
            let task = tokio::spawn(async move {
                fetch_until_settled(&node_fetch, id, on_update, &asked).await;
            });
            fetches.insert(id, (task, again));
        }

        while let Some(req) = rx.recv().await {
            match req {
                SyncRequest::SyncNow => {
                    sync_notify.notify_one();
                }
                SyncRequest::StartFetch(id) => {
                    fetches.retain(|_, (task, _)| !task.is_finished());
                    if let Some((_, again)) = fetches.get(&id) {
                        again.notify_one();
                        continue;
                    }
                    let node_fetch = Arc::clone(&node);
                    let on_update = Arc::clone(&on_fetch_update);
                    let again = Arc::new(Notify::new());
                    let asked = Arc::clone(&again);
                    let task = tokio::spawn(async move {
                        fetch_until_settled(&node_fetch, id, on_update, &asked).await;
                    });
                    fetches.insert(id, (task, again));
                }
                SyncRequest::CancelFetch(id) => {
                    if let Some((task, _)) = fetches.remove(&id) {
                        task.abort();
                    }
                }
                SyncRequest::Shutdown => break,
            }
        }
        for (task, _) in fetches.into_values() {
            task.abort();
        }

        let _stopped = stop_tx.send(true).is_ok();
        drop(stop_rx);
        nudge_task.abort();
        drop(nudge_task.await);
        node.shutdown().await;
    });
}

/// Fetches `id`, waiting out the other device being away. `again` asks for a try right now.
async fn fetch_until_settled(
    node: &SyncNode,
    id: ItemId,
    on_update: FetchCallback,
    again: &Notify,
) {
    // Once "offline" is on screen, only real progress or an outcome replaces it. Otherwise the card
    // would flicker at every attempt.
    let offline_shown = Arc::new(AtomicBool::new(false));
    let shown = Arc::clone(&offline_shown);
    let steady: FetchCallback = Arc::new(move |id, state| {
        let is_offline = state == FetchState::Offline;
        let is_attempt = matches!(state, FetchState::Fetching { total_bytes: 0, .. });
        if shown.load(Ordering::Relaxed) && (is_offline || is_attempt) {
            return;
        }
        shown.store(is_offline, Ordering::Relaxed);
        on_update(id, state);
    });
    while node.fetch_item(id, &steady).await == FetchState::Offline {
        tokio::select! {
            () = tokio::time::sleep(OFFLINE_RETRY) => {}
            () = again.notified() => offline_shown.store(false, Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use shelf_core::{FakeClock, PrivacyPolicy};
    use shelf_protocol::{DeviceId, Hlc, SyncOp, SyncOpKind};
    use shelf_store::{
        IngestOptions, IngestOutcome, RawRepresentation, ShelfStore, StoreConfig,
        ingest_clipboard_items,
    };

    use super::*;

    #[test]
    fn a_fetch_cancelled_and_asked_for_again_is_not_ended_by_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let device = DeviceId::new("local:test");
        let open = |dir: &tempfile::TempDir, device: &DeviceId| {
            ShelfStore::open(&StoreConfig::new(dir.path().into()), device.clone()).unwrap()
        };
        // Copied on a device that then told this one of it, without the content.
        let (far_dir, far) = (tempfile::tempdir().unwrap(), DeviceId::new("other:test"));
        let clock = FakeClock::new(1_000_000);
        let text = RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"on another device".to_vec(),
        };
        let stored = ingest_clipboard_items(
            &mut open(&far_dir, &far),
            &[vec![text]],
            None,
            &PrivacyPolicy::default(),
            &far,
            &clock,
            &IngestOptions::default(),
        );
        let Ok(IngestOutcome::Stored { item, .. }) = stored else {
            panic!("not stored: {stored:?}");
        };
        let told = SyncOp {
            op_id: item.id,
            hlc: Hlc::new(1_000_000, 0, far),
            item_id: item.id,
            kind: SyncOpKind::InsertItem { item: item.clone() },
        };
        open(&dir, &device)
            .apply_remote_sync_ops_batch(&[(1, told)], &[], &clock)
            .unwrap();

        let (said, heard) = std::sync::mpsc::channel();
        let on_fetch: FetchCallback = Arc::new(move |_, state| drop(said.send(state)));
        let cfg = SyncNodeConfig::loopback(dir.path().into(), device, "test");
        let bridge = SyncBridge::start(cfg, on_fetch).unwrap();
        let next = || heard.recv_timeout(Duration::from_secs(10)).unwrap();
        bridge.start_fetch(item.id);
        assert!(matches!(next(), FetchState::Fetching { .. }));
        // Nobody is paired, so it waits.
        assert_eq!(next(), FetchState::Offline);
        bridge.cancel_fetch(item.id);
        bridge.start_fetch(item.id);
        assert!(matches!(next(), FetchState::Fetching { .. }));
    }

    #[test]
    fn start_returns_non_blockingly_and_shutdown_cancels_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let device = DeviceId::new("local:test-fast");
        let on_fetch: FetchCallback = Arc::new(|_, _| {});
        let cfg = SyncNodeConfig::loopback(dir.path().into(), device, "test");
        let mut bridge = SyncBridge::start(cfg, on_fetch).unwrap();
        assert!(bridge.is_alive());
        bridge.shutdown();
        assert!(!bridge.is_alive());
    }
}
