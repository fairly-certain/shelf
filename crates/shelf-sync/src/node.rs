//! Managed background [`SyncNode`] running Shelf's sovereign Iroh listener and periodic peer
//! reconciler with bounded incoming connections and clean, cancellable shutdown.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use iroh::{Endpoint, EndpointId};
use shelf_core::{Clock, SystemClock};
use shelf_protocol::{DeviceId, FetchState, ItemId};
use shelf_store::{ShelfStore, StoreConfig, StoreError, SyncPeerRecord};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::SyncError;
use crate::budget::Limits;
use crate::endpoint::{EndpointOptions, RelayPolicy, bind_sovereign_endpoint};
use crate::engine::{
    CONNECT_TIMEOUT, FetchCallback, MutationCallback, PeerSyncReport, SessionPool, SyncContext,
    SyncOutcome, call_peer_inbox_direct, handle_incoming_connection_tracked, sync_with_peer_pooled,
};
use crate::fetch;
use crate::identity::{
    DEFAULT_SYNC_PORT, default_device_label, detect_direct_addrs, load_or_create_secret_key,
};
use crate::inbox_rpc::{InboxProbeCallback, InboxRpcRequest, InboxRpcResponse};
use crate::ticket::PairingTicket;

/// Hard ceiling on simultaneous inbound peer connections.
const MAX_CONCURRENT_INBOUND_CONNECTIONS: usize = 16;
/// Lean SQLite page cache cap for the sync worker's second connection (512 KiB, no mmap) so it
/// does not duplicate the main worker's 4 MiB cache + 32 MiB mmap window.
const SYNC_SQLITE_CACHE_KIB: u32 = 512;
/// An unfinished transfer nobody continued for this long is deleted at the next start.
const PARTIAL_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Minimum bytes moved before a sync pass or accepted connection drops SQLite's page cache.
const TRIM_MEMORY_THRESHOLD_BYTES: u64 = 1024 * 1024;

/// Configuration for starting a live [`SyncNode`].
#[derive(Clone)]
pub struct SyncNodeConfig {
    pub data_dir: PathBuf,
    pub device_id: DeviceId,
    pub device_name: String,
    pub port: u16,
    pub loopback_only: bool,
    pub relay_policy: RelayPolicy,
    pub sync_interval: Option<Duration>,
    pub on_remote_mutation: Option<MutationCallback>,
    pub inbox_probe: Option<InboxProbeCallback>,
}

impl std::fmt::Debug for SyncNodeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncNodeConfig")
            .field("data_dir", &self.data_dir)
            .field("device_id", &self.device_id)
            .field("device_name", &self.device_name)
            .field("port", &self.port)
            .field("loopback_only", &self.loopback_only)
            .finish_non_exhaustive()
    }
}

impl SyncNodeConfig {
    /// Standard LAN/Tailscale configuration binding UDP `DEFAULT_SYNC_PORT` (`47831`) with 3 s
    /// background peer sync.
    #[must_use]
    pub fn desktop(data_dir: PathBuf, device_id: DeviceId) -> Self {
        Self {
            data_dir,
            device_id,
            device_name: default_device_label(),
            port: DEFAULT_SYNC_PORT,
            loopback_only: false,
            relay_policy: RelayPolicy::Disabled,
            sync_interval: Some(Duration::from_secs(3)),
            on_remote_mutation: None,
            inbox_probe: None,
        }
    }

    /// Loopback-only test configuration (`127.0.0.1:0`, periodic background sync disabled).
    #[must_use]
    pub fn loopback(data_dir: PathBuf, device_id: DeviceId, name: impl Into<String>) -> Self {
        Self {
            data_dir,
            device_id,
            device_name: name.into(),
            port: 0,
            loopback_only: true,
            relay_policy: RelayPolicy::Disabled,
            sync_interval: None,
            on_remote_mutation: None,
            inbox_probe: None,
        }
    }
}

/// Live sovereign P2P sync node owning an `iroh 1.6` [`Endpoint`] and its background tasks.
pub struct SyncNode {
    endpoint: Endpoint,
    ctx: SyncContext,
    pool: SessionPool,
    device_name: String,
    relay_url: Option<String>,
    loopback_only: bool,
    shutdown_tx: watch::Sender<bool>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
    reconcile_task: Mutex<Option<JoinHandle<()>>>,
    #[cfg(test)]
    inbound: Arc<Semaphore>,
}

impl std::fmt::Debug for SyncNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncNode")
            .field("endpoint_id", &self.endpoint.id().to_string())
            .field("device_name", &self.device_name)
            .finish_non_exhaustive()
    }
}

impl SyncNode {
    /// Loads (or generates `0600`) this device's Ed25519 identity, opens one shared `ShelfStore`,
    /// binds the sovereign Iroh endpoint, and spawns bounded accept and optional periodic
    /// reconciliation tasks.
    pub async fn start(config: SyncNodeConfig) -> Result<Self, SyncError> {
        Self::start_with(config, Limits::ORDINARY).await
    }

    pub(crate) async fn start_with(
        config: SyncNodeConfig,
        limits: Limits,
    ) -> Result<Self, SyncError> {
        let secret_key = load_or_create_secret_key(&config.data_dir)?;
        let mut store_config = StoreConfig::new(config.data_dir.clone());
        store_config.sqlite_cache_kib = SYNC_SQLITE_CACHE_KIB;
        store_config.mmap_bytes = 0;
        let store = ShelfStore::open(&store_config, config.device_id.clone())?;
        store.sweep_partials(
            UNIX_EPOCH + Duration::from_millis(SystemClock.now_unix_ms()),
            PARTIAL_MAX_AGE,
        )?;
        drop(store.trim_memory());
        let relay_url = match &config.relay_policy {
            RelayPolicy::Custom(urls) => urls.first().cloned(),
            RelayPolicy::Disabled => None,
        };

        let endpoint = if config.loopback_only {
            let mut opts = EndpointOptions::loopback(secret_key);
            opts.relay_policy = config.relay_policy.clone();
            bind_sovereign_endpoint(opts).await?
        } else {
            let mut primary = EndpointOptions::listen_udp(secret_key.clone(), config.port);
            primary.relay_policy = config.relay_policy.clone();
            match bind_sovereign_endpoint(primary).await {
                Ok(ep) => ep,
                Err(_) if config.port != 0 => {
                    // Graceful fallback to ephemeral port if `DEFAULT_SYNC_PORT` is already bound.
                    let mut fallback = EndpointOptions::listen_udp(secret_key, 0);
                    fallback.relay_policy = config.relay_policy.clone();
                    bind_sovereign_endpoint(fallback).await?
                }
                Err(err) => return Err(err),
            }
        };

        let ctx = SyncContext {
            store: Arc::new(Mutex::new(store)),
            device_id: config.device_id,
            device_name: config.device_name.clone(),
            on_remote_mutation: config.on_remote_mutation,
            inbox_probe: config.inbox_probe,
            limits,
        };
        let pool = SessionPool::new();

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let inbound_permits = Arc::new(Semaphore::new(MAX_CONCURRENT_INBOUND_CONNECTIONS));

        #[cfg(test)]
        let inbound = Arc::clone(&inbound_permits);

        let ep_accept = endpoint.clone();
        let ctx_accept = ctx.clone();
        let mut rx_accept = shutdown_rx.clone();
        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = rx_accept.changed() => break,
                    incoming = ep_accept.accept() => {
                        let Some(inc) = incoming else {
                            break;
                        };
                        let Ok(permit) = Arc::clone(&inbound_permits).try_acquire_owned() else {
                            continue;
                        };
                        let ctx_conn = ctx_accept.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            // Never call `into_0rtt()` — enforce full 1-RTT PQ TLS 1.3 handshake.
                            // One that is never finished must not keep a place either.
                            if let Ok(Ok(conn)) = timeout(CONNECT_TIMEOUT, inc).await {
                                let moved =
                                    handle_incoming_connection_tracked(conn, ctx_conn.clone())
                                        .await
                                        .unwrap_or(0);
                                if moved >= TRIM_MEMORY_THRESHOLD_BYTES {
                                    drop(
                                        ctx_conn
                                            .with_store(|store| {
                                                drop(store.trim_memory());
                                                Ok(())
                                            })
                                            .await,
                                    );
                                }
                            }
                        });
                    }
                }
            }
        });

        let reconcile_task = config.sync_interval.map(|interval| {
            let ep_rec = endpoint.clone();
            let ctx_rec = ctx.clone();
            let pool_rec = pool.clone();
            let mut rx_rec = shutdown_rx;
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = rx_rec.changed() => break,
                        _ = ticker.tick() => {
                            let peers = match ctx_rec
                                .with_store(|store| Ok(store.list_sync_peers(false)?))
                                .await
                            {
                                Ok(list) => list,
                                Err(_) => continue,
                            };
                            for peer in peers {
                                if *rx_rec.borrow() {
                                    break;
                                }
                                drop(sync_and_note(&ep_rec, &peer, &ctx_rec, &pool_rec).await);
                            }
                            if !*rx_rec.borrow() {
                                drop(
                                    ctx_rec
                                        .with_store(|store| {
                                            drop(store.trim_memory());
                                            Ok(())
                                        })
                                        .await,
                                );
                            }
                        }
                    }
                }
            })
        });

        Ok(Self {
            endpoint,
            ctx,
            pool,
            device_name: config.device_name,
            relay_url,
            loopback_only: config.loopback_only,
            shutdown_tx,
            accept_task: Mutex::new(Some(accept_task)),
            reconcile_task: Mutex::new(reconcile_task),
            #[cfg(test)]
            inbound,
        })
    }

    /// Peer connections being served right now.
    #[cfg(test)]
    pub(crate) fn inbound_connections(&self) -> usize {
        MAX_CONCURRENT_INBOUND_CONNECTIONS - self.inbound.available_permits()
    }

    /// Stable ID of the warm pooled connection to `peer`, if one is cached.
    #[cfg(test)]
    pub(crate) fn pooled_conn_stable_id(&self, peer: EndpointId) -> Option<usize> {
        self.pool.stable_id(peer)
    }

    /// Returns this node's authenticated Ed25519 [`EndpointId`].
    #[must_use]
    pub fn endpoint_id(&self) -> EndpointId {
        self.endpoint.id()
    }

    /// Returns the local UDP socket port actually bound by this endpoint.
    #[must_use]
    pub fn bound_port(&self) -> u16 {
        self.endpoint
            .bound_sockets()
            .into_iter()
            .next()
            .map_or(DEFAULT_SYNC_PORT, |s| s.port())
    }

    /// Returns candidate direct addresses suitable for a [`PairingTicket`].
    #[must_use]
    pub fn advertised_addrs(&self) -> Vec<SocketAddr> {
        let port = self.bound_port();
        if self.loopback_only {
            return vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))];
        }
        let detected = detect_direct_addrs(port);
        if !detected.is_empty() {
            return detected;
        }
        self.endpoint
            .bound_sockets()
            .into_iter()
            .filter(|a| !a.ip().is_unspecified())
            .collect()
    }

    /// Generates a shareable `shelf://pair?...` [`PairingTicket`] for this running node.
    pub fn pairing_ticket(
        &self,
        name_override: Option<&str>,
        extra_addrs: &[SocketAddr],
    ) -> Result<PairingTicket, SyncError> {
        let mut addrs = self.advertised_addrs();
        for addr in extra_addrs {
            if !addrs.contains(addr) {
                addrs.push(*addr);
            }
        }
        let label = name_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.device_name);
        PairingTicket::new(self.endpoint.id(), label, addrs, self.relay_url.clone())
    }

    /// Triggers an immediate bidirectional E2EE sync across all active paired peers (or one
    /// specific peer if `peer_id_filter` is provided). When syncing all peers, offline/sleeping
    /// peers do not prevent healthy peers from syncing.
    pub async fn sync_now(
        &self,
        peer_id_filter: Option<&str>,
    ) -> Result<Vec<PeerSyncReport>, SyncError> {
        let filter = peer_id_filter.map(ToOwned::to_owned);
        let peers = self
            .ctx
            .with_store(move |store| {
                if let Some(target_id) = filter {
                    match store.get_sync_peer(&target_id)? {
                        Some(p) if p.is_active() => Ok(vec![p]),
                        _ => Err(SyncError::UnauthorizedPeer { peer_id: target_id }),
                    }
                } else {
                    Ok(store.list_sync_peers(false)?)
                }
            })
            .await?;

        let mut reports = Vec::with_capacity(peers.len());
        let mut total_moved_bytes: u64 = 0;
        let mut first_err: Option<SyncError> = None;
        for peer in &peers {
            match sync_and_note(&self.endpoint, peer, &self.ctx, &self.pool).await {
                Ok(outcome) => {
                    total_moved_bytes += outcome.moved_bytes;
                    reports.push(outcome.report);
                }
                Err(err) => {
                    if peer_id_filter.is_some() {
                        return Err(err);
                    }
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        if total_moved_bytes >= TRIM_MEMORY_THRESHOLD_BYTES {
            drop(
                self.ctx
                    .with_store(|store| {
                        drop(store.trim_memory());
                        Ok(())
                    })
                    .await,
            );
        }
        if reports.is_empty()
            && let Some(err) = first_err
        {
            return Err(err);
        }
        Ok(reports)
    }

    /// Sends an authenticated inbox management RPC to an active paired peer over a dedicated
    /// unpooled connection so warm clip-sync sessions are never disrupted.
    pub async fn call_peer_inbox(
        &self,
        endpoint_id: &str,
        request: InboxRpcRequest,
    ) -> Result<InboxRpcResponse, SyncError> {
        let target_id = endpoint_id.to_owned();
        let peer = self
            .ctx
            .with_store(move |store| match store.get_sync_peer(&target_id)? {
                Some(p) if p.is_active() => Ok(p),
                _ => Err(SyncError::UnauthorizedPeer { peer_id: target_id }),
            })
            .await?;
        call_peer_inbox_direct(&self.endpoint, &peer, request).await
    }

    /// Pulls everything `id` is missing from whichever paired device has it, reporting progress
    /// through `on_update` (at most about ten times a second) and returning the final state, which is
    /// also reported. Dropping the future cancels the transfer, stops the sender, and keeps the bytes
    /// already received for the next attempt.
    pub async fn fetch_item(&self, id: ItemId, on_update: &FetchCallback) -> FetchState {
        let state = fetch::fetch_item(&self.endpoint, &self.ctx, id, on_update).await;
        on_update(id, state.clone());
        state
    }

    /// Stops background accept/reconcile tasks and closes the Iroh endpoint cleanly.
    pub async fn shutdown(&self) {
        let _sent = self.shutdown_tx.send(true).is_ok();
        let rec = self
            .reconcile_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = rec {
            handle.abort();
            drop(handle.await);
        }
        let acc = self
            .accept_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = acc {
            handle.abort();
            drop(handle.await);
        }
        self.pool.close_all();
        self.endpoint.close().await;
    }
}

/// Runs one sync pass and records what a person has to act on or may wonder about, so the status can
/// show it.
async fn sync_and_note(
    endpoint: &Endpoint,
    peer: &SyncPeerRecord,
    ctx: &SyncContext,
    pool: &SessionPool,
) -> Result<SyncOutcome, SyncError> {
    let result = sync_with_peer_pooled(endpoint, peer, ctx, pool).await;
    let note = match &result {
        Ok(outcome) => outcome.report.note.clone(),
        Err(
            err @ (SyncError::VersionMismatch { .. }
            | SyncError::NotApproved { .. }
            | SyncError::Store(StoreError::DiskFull | StoreError::Io(_))
            | SyncError::Io(_)),
        ) => Some(err.to_string()),
        // Being offline is normal and says nothing new.
        Err(_) => return result,
    };
    if note != peer.last_error {
        let id = peer.endpoint_id.clone();
        ctx.with_store(move |store| Ok(store.set_peer_error(&id, note.as_deref())?))
            .await?;
    }
    result
}
