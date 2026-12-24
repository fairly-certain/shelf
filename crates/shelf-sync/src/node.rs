//! Managed background [`SyncNode`] running Shelf's sovereign Iroh listener and periodic peer
//! reconciler with bounded incoming connections and clean, cancellable shutdown.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iroh::{Endpoint, EndpointId};
use shelf_core::{Clock, SystemClock};
use shelf_protocol::{ContentHash, DeviceId, FetchState, ItemId, RepresentationMeta};
use shelf_store::{ShelfStore, StoreConfig, SyncPeerRecord};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle;

use crate::SyncError;
use crate::endpoint::{EndpointOptions, RelayPolicy, bind_sovereign_endpoint};
use crate::engine::{
    FetchCallback, MutationCallback, PeerSyncReport, SyncContext, fetch_blob_from_peer,
    handle_incoming_connection, sync_with_peer,
};
use crate::identity::{
    DEFAULT_SYNC_PORT, default_device_label, detect_direct_addrs, load_or_create_secret_key,
};
use crate::ticket::PairingTicket;
use crate::wire::MAX_FETCH_BLOB_BYTES;

/// Hard ceiling on simultaneous inbound peer connections.
const MAX_CONCURRENT_INBOUND_CONNECTIONS: usize = 16;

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
        }
    }
}

/// Live sovereign P2P sync node owning an `iroh 1.6` [`Endpoint`] and its background tasks.
pub struct SyncNode {
    endpoint: Endpoint,
    ctx: SyncContext,
    device_name: String,
    relay_url: Option<String>,
    loopback_only: bool,
    shutdown_tx: watch::Sender<bool>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
    reconcile_task: Mutex<Option<JoinHandle<()>>>,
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
        let secret_key = load_or_create_secret_key(&config.data_dir)?;
        let store = ShelfStore::open(
            &StoreConfig::new(config.data_dir.clone()),
            config.device_id.clone(),
        )?;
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
            on_remote_mutation: config.on_remote_mutation,
        };

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let inbound_permits = Arc::new(Semaphore::new(MAX_CONCURRENT_INBOUND_CONNECTIONS));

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
                            if let Ok(conn) = inc.await {
                                drop(handle_incoming_connection(conn, ctx_conn).await);
                            }
                        });
                    }
                }
            }
        });

        let reconcile_task = config.sync_interval.map(|interval| {
            let ep_rec = endpoint.clone();
            let ctx_rec = ctx.clone();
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
                                drop(sync_with_peer(&ep_rec, &peer, &ctx_rec).await);
                            }
                        }
                    }
                }
            })
        });

        Ok(Self {
            endpoint,
            ctx,
            device_name: config.device_name,
            relay_url,
            loopback_only: config.loopback_only,
            shutdown_tx,
            accept_task: Mutex::new(Some(accept_task)),
            reconcile_task: Mutex::new(reconcile_task),
        })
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

    /// Validates and persists a remote peer from a `shelf://pair?...` [`PairingTicket`].
    pub fn pair_ticket(
        &self,
        ticket: &PairingTicket,
        name_override: Option<&str>,
    ) -> Result<SyncPeerRecord, SyncError> {
        if ticket.endpoint_id == self.endpoint.id() {
            return Err(SyncError::InvalidTicket(
                "cannot pair a device with itself".into(),
            ));
        }
        let name = name_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&ticket.name)
            .to_owned();
        let record = SyncPeerRecord {
            endpoint_id: ticket.endpoint_id.to_string(),
            name,
            addrs: ticket.addrs.iter().map(ToString::to_string).collect(),
            relay_url: ticket.relay_url.clone(),
            last_pulled_seq: 0,
            last_pushed_seq: 0,
            last_seen_ms: None,
            created_at_ms: SystemClock.now_unix_ms(),
            revoked: false,
        };
        let guard = self
            .ctx
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.upsert_sync_peer(&record)?;
        Ok(record)
    }

    /// Revokes a paired peer in `sync_peers`.
    pub fn revoke_peer(&self, endpoint_id: &str) -> Result<bool, SyncError> {
        let guard = self
            .ctx
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard.revoke_sync_peer(endpoint_id)?)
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
                        Some(p) if !p.revoked => Ok(vec![p]),
                        _ => Err(SyncError::UnauthorizedPeer { peer_id: target_id }),
                    }
                } else {
                    Ok(store.list_sync_peers(false)?)
                }
            })
            .await?;

        let mut reports = Vec::with_capacity(peers.len());
        let mut first_err: Option<SyncError> = None;
        for peer in &peers {
            match sync_with_peer(&self.endpoint, peer, &self.ctx).await {
                Ok(report) => reports.push(report),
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
        if reports.is_empty()
            && let Some(err) = first_err
        {
            return Err(err);
        }
        Ok(reports)
    }

    /// Lazily fetches a missing full-resolution blob from any active paired peer, verifies its
    /// BLAKE3 digest, and persists it into the local `BlobStore`.
    pub async fn fetch_missing_blob(
        &self,
        hash: ContentHash,
        max_bytes: u64,
    ) -> Result<bool, SyncError> {
        let already_present = self
            .ctx
            .with_store(move |store| Ok(store.blobs().has_blob(hash)))
            .await?;
        if already_present {
            return Ok(true);
        }

        let peers = self
            .ctx
            .with_store(|store| Ok(store.list_sync_peers(false)?))
            .await?;
        let cap = max_bytes.min(MAX_FETCH_BLOB_BYTES);
        for peer in &peers {
            if let Ok(Some(bytes)) =
                fetch_blob_from_peer(&self.endpoint, peer, &self.ctx.device_id, hash, cap).await
            {
                self.ctx
                    .with_store(move |store| {
                        let _ = store.blobs().put_blob(&bytes)?;
                        Ok(())
                    })
                    .await?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Pulls everything `id` is missing from whichever paired device has it, reporting progress
    /// through `on_update` and returning the final state. Dropping the future cancels the transfer
    /// and keeps any bytes already received.
    pub async fn fetch_item(&self, id: ItemId, on_update: &FetchCallback) -> FetchState {
        let missing = self
            .ctx
            .with_store(move |store| {
                Ok(store.get_item(id)?.map(|item| {
                    item.representations
                        .into_iter()
                        .filter(|rep| !store.blobs().has_blob(rep.blob_hash))
                        .collect::<Vec<_>>()
                }))
            })
            .await;
        let state = match missing {
            Ok(None) => FetchState::Gone,
            Ok(Some(reps)) => self.fetch_representations(id, &reps, on_update).await,
            Err(err) => FetchState::Failed {
                message: err.to_string(),
            },
        };
        on_update(id, state.clone());
        state
    }

    async fn fetch_representations(
        &self,
        id: ItemId,
        reps: &[RepresentationMeta],
        on_update: &FetchCallback,
    ) -> FetchState {
        let total_bytes = reps.iter().map(|rep| rep.byte_size).sum();
        let mut received_bytes = 0;
        for rep in reps {
            on_update(
                id,
                FetchState::Fetching {
                    received_bytes,
                    total_bytes,
                },
            );
            match self
                .fetch_missing_blob(rep.blob_hash, MAX_FETCH_BLOB_BYTES)
                .await
            {
                Ok(true) => received_bytes += rep.byte_size,
                Ok(false) => return FetchState::Offline,
                Err(err) => {
                    return FetchState::Failed {
                        message: err.to_string(),
                    };
                }
            }
        }
        FetchState::Done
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
        self.endpoint.close().await;
    }
}
