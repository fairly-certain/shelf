//! Single-thread Tokio runtime bridge owning Shelf's sovereign [`SyncNode`] inside `shelf-desktop`.
//!
//! Only spawned when at least one active paired peer exists in `sync_peers`, keeping sync RAM and
//! CPU overhead strictly zero for local-only installations. Coalesces rapid `SyncNow` nudges, runs
//! `FetchBlob` concurrently without blocking `Shutdown`, and joins cleanly on `Drop`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use shelf_protocol::{ContentHash, DeviceId, FetchState, ItemId};
use shelf_sync::{FetchCallback, MutationCallback, SyncNode, SyncNodeConfig};
use tokio::sync::{Notify, mpsc as async_mpsc, watch};

const BLOB_FETCH_WAIT_TIMEOUT: Duration = Duration::from_millis(2_500);

enum SyncRequest {
    SyncNow,
    FetchBlob {
        hash: ContentHash,
        max_bytes: u64,
        reply: mpsc::Sender<bool>,
    },
    StartFetch(ItemId),
    CancelFetch(ItemId),
    Shutdown,
}

/// Owned handle to Shelf's embedded P2P sync thread.
pub(crate) struct SyncBridge {
    tx: async_mpsc::UnboundedSender<SyncRequest>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for SyncBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncBridge")
            .field("running", &self.thread.is_some())
            .finish_non_exhaustive()
    }
}

impl SyncBridge {
    /// Spawns the named `shelf-sync` thread running a single-threaded Tokio runtime hosting
    /// [`SyncNode`]. Returns `Ok(SyncBridge)` once the endpoint has bound, or `Err` if binding
    /// fails.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(spawn): SyncBridge owns and cleanly joins its single shelf-sync thread on Drop"
    )]
    pub(crate) fn start(
        data_dir: PathBuf,
        device_id: DeviceId,
        on_remote_mutation: MutationCallback,
        on_fetch_update: FetchCallback,
    ) -> Result<Self, String> {
        let (tx, rx) = async_mpsc::unbounded_channel::<SyncRequest>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

        let handle = std::thread::Builder::new()
            .name("shelf-sync".into())
            .spawn(move || {
                run_sync_thread(
                    data_dir,
                    device_id,
                    on_remote_mutation,
                    on_fetch_update,
                    rx,
                    ready_tx,
                );
            })
            .map_err(|e| format!("failed to spawn shelf-sync thread: {e}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                tx,
                thread: Some(handle),
            }),
            Ok(Err(err)) => {
                drop(handle.join());
                Err(err)
            }
            Err(_) => {
                drop(tx.send(SyncRequest::Shutdown));
                drop(handle.join());
                Err("timed out starting shelf-sync node".into())
            }
        }
    }

    /// Non-blockingly nudges the background [`SyncNode`] to push newly captured local ops right
    /// away instead of waiting for the next periodic tick.
    pub(crate) fn trigger_sync_now(&self) {
        drop(self.tx.send(SyncRequest::SyncNow));
    }

    /// Starts pulling everything `id` is missing. Returns at once; progress and the outcome arrive
    /// through the [`FetchCallback`]. Asking again while a fetch is running does nothing.
    pub(crate) fn start_fetch(&self, id: ItemId) {
        drop(self.tx.send(SyncRequest::StartFetch(id)));
    }

    /// Cancels a running fetch. Its callback receives [`FetchState::Cancelled`].
    pub(crate) fn cancel_fetch(&self, id: ItemId) {
        drop(self.tx.send(SyncRequest::CancelFetch(id)));
    }

    /// Synchronously requests a missing full-resolution blob from paired peers (called only on
    /// `shelf-worker`, never on the Metal UI thread).
    pub(crate) fn fetch_blob(&self, hash: ContentHash, max_bytes: u64) -> bool {
        let (reply_tx, reply_rx) = mpsc::channel::<bool>();
        if self
            .tx
            .send(SyncRequest::FetchBlob {
                hash,
                max_bytes,
                reply: reply_tx,
            })
            .is_err()
        {
            return false;
        }
        reply_rx
            .recv_timeout(BLOB_FETCH_WAIT_TIMEOUT)
            .unwrap_or(false)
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
    data_dir: PathBuf,
    device_id: DeviceId,
    on_remote_mutation: MutationCallback,
    on_fetch_update: FetchCallback,
    mut rx: async_mpsc::UnboundedReceiver<SyncRequest>,
    ready_tx: mpsc::Sender<Result<(), String>>,
) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            drop(ready_tx.send(Err(format!("tokio runtime error: {err}"))));
            return;
        }
    };

    rt.block_on(async move {
        let mut cfg = SyncNodeConfig::desktop(data_dir, device_id);
        cfg.on_remote_mutation = Some(on_remote_mutation);
        let node = match SyncNode::start(cfg).await {
            Ok(n) => {
                drop(ready_tx.send(Ok(())));
                Arc::new(n)
            }
            Err(err) => {
                drop(ready_tx.send(Err(err.to_string())));
                return;
            }
        };

        let (stop_tx, stop_rx) = watch::channel(false);
        let sync_notify = Arc::new(Notify::new());

        // Dedicated coalescing task for immediate `SyncNow` nudges so rapid copies merge into a
        // single pass and never block `Shutdown` or `FetchBlob`.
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

        let mut fetches: HashMap<ItemId, tokio::task::JoinHandle<()>> = HashMap::new();

        while let Some(req) = rx.recv().await {
            match req {
                SyncRequest::SyncNow => {
                    sync_notify.notify_one();
                }
                SyncRequest::FetchBlob {
                    hash,
                    max_bytes,
                    reply,
                } => {
                    let node_fetch = Arc::clone(&node);
                    let mut stop_fetch = stop_rx.clone();
                    tokio::spawn(async move {
                        let ok = tokio::select! {
                            _ = stop_fetch.changed() => false,
                            res = node_fetch.fetch_missing_blob(hash, max_bytes) => {
                                res.unwrap_or(false)
                            }
                        };
                        let _sent = reply.send(ok).is_ok();
                    });
                }
                SyncRequest::StartFetch(id) => {
                    fetches.retain(|_, task| !task.is_finished());
                    let node_fetch = Arc::clone(&node);
                    let on_update = Arc::clone(&on_fetch_update);
                    fetches.entry(id).or_insert_with(|| {
                        tokio::spawn(async move {
                            let _final = node_fetch.fetch_item(id, &on_update).await;
                        })
                    });
                }
                SyncRequest::CancelFetch(id) => {
                    if let Some(task) = fetches.remove(&id)
                        && !task.is_finished()
                    {
                        task.abort();
                        on_fetch_update(id, FetchState::Cancelled);
                    }
                }
                SyncRequest::Shutdown => break,
            }
        }
        for (_, task) in fetches {
            task.abort();
        }

        let _stopped = stop_tx.send(true).is_ok();
        drop(stop_rx);
        nudge_task.abort();
        drop(nudge_task.await);
        node.shutdown().await;
    });
}
