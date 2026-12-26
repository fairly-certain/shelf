//! Bidirectional sync protocol engine: approved-peer enforcement on every frame, `Hello`-gated
//! version negotiation, single-transaction HLC batch reconciliation, bounded eager content, and
//! non-blocking SQLite I/O. Content that does not fit in a batch moves through [`crate::fetch`].

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iroh::endpoint::{Connection, ConnectionError, RecvStream, SendStream, VarInt};
use iroh::{Endpoint, EndpointId};
use serde::{Deserialize, Serialize};
use shelf_core::{Clock, SystemClock};
use shelf_protocol::{DeviceId, FetchState, ItemId, RepresentationMeta, SyncOp, SyncOpKind};
use shelf_store::{
    ContentPart, MissingPart, ShareState, ShelfStore, StagedFile, StoreError, SyncPeerRecord,
    detect_tailscale_serve_url, is_local_inbox_listening, local_inbox_port,
};

use crate::SyncError;
use crate::budget::{Budget, Limits, Take};
use crate::endpoint::{
    ALPN_SHELF_SYNC, APP_ERR_PROTOCOL, APP_ERR_UNAUTHORIZED, APP_ERR_ZERO_RTT_REJECTED,
};
use crate::fetch::{PartEnd, receive_part, serve_fetch};
use crate::inbox_rpc::{
    INBOX_RPC_MAX_FRAME_BYTES, InboxProbeCallback, InboxRpcRequest, InboxRpcResponse,
    handle_local_inbox_rpc,
};
use crate::ticket::endpoint_addr_from_parts;
use crate::wire::{
    EAGER_MAX_BYTES, EAGER_TEXT_MAX_BYTES, InlineBlob, MAX_BATCH_PAYLOAD_BYTES, MAX_FRAME_BYTES,
    MAX_OPS_PER_BATCH, SyncFrame, WIRE_PROTOCOL_VERSION, read_frame, write_frame,
};

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long either side waits for the other's next frame or bytes.
pub(crate) const RPC_TIMEOUT: Duration = Duration::from_secs(15);
/// Timeout for one authenticated peer inbox RPC round trip.
const INBOX_RPC_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum encoded `PushOps` size eligible to be pipelined immediately after `PullOps` on the
/// same bidi stream (well below QUIC's ~1.2 MiB initial stream receive window).
const PIPELINE_MAX_BYTES: u64 = 64 * 1024;

/// Optional callback invoked when remote sync ops mutate local SQLite state (e.g. ping `shelf.sock`).
pub type MutationCallback = Arc<dyn Fn() + Send + Sync>;

/// Receives progress and the final outcome of [`crate::SyncNode::fetch_item`].
pub type FetchCallback = Arc<dyn Fn(ItemId, FetchState) + Send + Sync>;

/// Shared runtime context for sync handlers and outbound peer jobs.
///
/// Owns a single shared [`ShelfStore`] handle behind a `Mutex` and runs all SQLite / Zstd disk
/// operations on Tokio's blocking pool so `busy_timeout` never stalls QUIC keep-alives.
#[derive(Clone)]
pub struct SyncContext {
    pub store: Arc<Mutex<ShelfStore>>,
    pub device_id: DeviceId,
    pub device_name: String,
    pub on_remote_mutation: Option<MutationCallback>,
    pub inbox_probe: Option<InboxProbeCallback>,
    pub(crate) limits: Limits,
}

impl std::fmt::Debug for SyncContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncContext")
            .field("device_id", &self.device_id)
            .finish_non_exhaustive()
    }
}

impl SyncContext {
    /// Executes a synchronous SQLite/BlobStore closure on Tokio's blocking thread pool using the
    /// single shared [`ShelfStore`] connection.
    pub(crate) async fn with_store<F, T>(&self, f: F) -> Result<T, SyncError>
    where
        F: FnOnce(&mut ShelfStore) -> Result<T, SyncError> + Send + 'static,
        T: Send + 'static,
    {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || {
            let mut guard = store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            f(&mut guard)
        })
        .await
        .map_err(|e| SyncError::Wire(format!("blocking store task panicked: {e}")))?
    }

    pub(crate) fn notify_mutated(&self) {
        if let Some(ref cb) = self.on_remote_mutation {
            cb();
        }
    }
}

/// Summary of a single bidirectional sync pass against one paired peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSyncReport {
    pub endpoint_id: String,
    pub name: String,
    pub pulled_applied: u32,
    pub pulled_ignored: u32,
    pub pushed_ops: u32,
    pub inline_blobs_received: u32,
    pub inline_thumbs_received: u32,
    /// Something a person may want to know about a pass that otherwise went well.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

fn is_peer_authorized(store: &ShelfStore, remote_id: &str) -> Result<bool, SyncError> {
    Ok(store
        .get_sync_peer(remote_id)?
        .is_some_and(|peer| peer.is_active()))
}

async fn require_authorized(ctx: &SyncContext, remote_id: &str) -> Result<(), SyncError> {
    let peer_id = remote_id.to_owned();
    ctx.with_store(move |store| {
        if is_peer_authorized(store, &peer_id)? {
            Ok(())
        } else {
            Err(SyncError::UnauthorizedPeer { peer_id })
        }
    })
    .await
}

struct PooledConn {
    conn: Connection,
    device_id: DeviceId,
}

/// Pool of warm, `Hello`-negotiated QUIC connections keyed by remote [`EndpointId`].
///
/// Used exclusively for metadata and inline sync passes. Large blob and file fetches in
/// [`crate::fetch`] always open dedicated unpooled connections so cancellation stops the sender.
#[derive(Clone, Default)]
pub(crate) struct SessionPool {
    inner: Arc<Mutex<HashMap<EndpointId, PooledConn>>>,
}

impl std::fmt::Debug for SessionPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let len = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        f.debug_struct("SessionPool")
            .field("cached_peers", &len)
            .finish()
    }
}

impl SessionPool {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn get(&self, endpoint_id: EndpointId) -> Option<(Connection, DeviceId)> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = guard.get(&endpoint_id)?;
        if entry.conn.close_reason().is_some() {
            guard.remove(&endpoint_id);
            return None;
        }
        Some((entry.conn.clone(), entry.device_id.clone()))
    }

    fn insert(&self, endpoint_id: EndpointId, conn: Connection, device_id: DeviceId) {
        let new_id = conn.stable_id();
        let replaced = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(endpoint_id, PooledConn { conn, device_id });
        if let Some(old) = replaced
            && old.conn.stable_id() != new_id
        {
            old.conn.close(VarInt::from_u32(0), b"replaced");
        }
    }

    fn evict_if_match(&self, endpoint_id: EndpointId, stable_id: usize) {
        let removed = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard
                .get(&endpoint_id)
                .is_some_and(|entry| entry.conn.stable_id() == stable_id)
            {
                guard.remove(&endpoint_id)
            } else {
                None
            }
        };
        if let Some(old) = removed {
            old.conn.close(VarInt::from_u32(0), b"evicted");
        }
    }

    fn evict(&self, endpoint_id: EndpointId) {
        let removed = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&endpoint_id);
        if let Some(old) = removed {
            old.conn.close(VarInt::from_u32(0), b"evicted");
        }
    }

    pub(crate) fn close_all(&self) {
        let drained: Vec<PooledConn> = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        for entry in drained {
            entry.conn.close(VarInt::from_u32(0), b"shutdown");
        }
    }

    #[cfg(test)]
    pub(crate) fn stable_id(&self, endpoint_id: EndpointId) -> Option<usize> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&endpoint_id)
            .map(|entry| entry.conn.stable_id())
    }
}

pub(crate) struct SyncOutcome {
    pub(crate) report: PeerSyncReport,
    pub(crate) moved_bytes: u64,
}

enum ExchangeError {
    /// Transport/stream error on an existing connection (safe to evict & retry once if warm).
    Transport(SyncError),
    /// Explicit peer rejection (`Error` frame, unauthorized, version mismatch) or local error.
    Fatal(SyncError),
}

impl ExchangeError {
    fn into_sync_error(self) -> SyncError {
        match self {
            Self::Transport(err) | Self::Fatal(err) => err,
        }
    }
}

/// Handles one incoming authenticated Iroh QUIC connection from a remote peer.
pub async fn handle_incoming_connection(
    conn: Connection,
    ctx: SyncContext,
) -> Result<(), SyncError> {
    handle_incoming_connection_tracked(conn, ctx)
        .await
        .map(|_| ())
}

pub(crate) async fn handle_incoming_connection_tracked(
    conn: Connection,
    ctx: SyncContext,
) -> Result<u64, SyncError> {
    let remote_id = conn.remote_id().to_string();
    if let Err(err) = require_authorized(&ctx, &remote_id).await {
        conn.close(APP_ERR_UNAUTHORIZED, b"unauthorized peer");
        return Err(err);
    }

    // Negotiated once on the connection's first bidi stream; warm streams skip `Hello`.
    let mut negotiated_device: Option<DeviceId> = None;
    let mut total_moved_bytes: u64 = 0;
    while let Ok((mut send, mut recv)) = conn.accept_bi().await {
        if recv.is_0rtt() {
            conn.close(APP_ERR_ZERO_RTT_REJECTED, b"0-rtt rejected");
            return Err(SyncError::Wire("rejected 0-rtt stream".into()));
        }
        // Checked again for every frame, so revoking a peer ends sessions that are already open.
        match handle_bidi_stream(
            &remote_id,
            &mut send,
            &mut recv,
            &ctx,
            &mut negotiated_device,
            &mut total_moved_bytes,
        )
        .await
        {
            Ok(()) => {
                drop(send.finish());
            }
            Err(err @ SyncError::UnauthorizedPeer { .. }) => {
                conn.close(APP_ERR_UNAUTHORIZED, b"unauthorized peer");
                return Err(err);
            }
            Err(err) => {
                let message = err.to_string();
                drop(write_frame(&mut send, &SyncFrame::Error { message }).await);
                drop(send.finish());
                // Closing discards anything still in flight, so let the explanation arrive first.
                drop(tokio::time::timeout(Duration::from_secs(1), send.stopped()).await);
                conn.close(APP_ERR_PROTOCOL, b"protocol error");
                return Err(err);
            }
        }
    }
    Ok(total_moved_bytes)
}

async fn handle_bidi_stream(
    remote_id: &str,
    send: &mut SendStream,
    recv: &mut RecvStream,
    ctx: &SyncContext,
    negotiated_device: &mut Option<DeviceId>,
    total_moved_bytes: &mut u64,
) -> Result<(), SyncError> {
    // Track pushed bytes per bidi stream so warm connections never trip the pass cap over time.
    let mut pushed_bytes: u64 = 0;

    while let Some(frame) = tokio::time::timeout(RPC_TIMEOUT, read_frame(recv, MAX_FRAME_BYTES))
        .await
        .map_err(|_| SyncError::Wire("incoming stream timed out".into()))??
    {
        require_authorized(ctx, remote_id).await?;

        match frame {
            SyncFrame::Hello {
                protocol_version,
                device_id,
            } => {
                if protocol_version != WIRE_PROTOCOL_VERSION {
                    return Err(SyncError::Wire(format!(
                        "this Shelf speaks sync version {WIRE_PROTOCOL_VERSION} and yours speaks \
                         {protocol_version}. Update Shelf on both machines"
                    )));
                }
                *negotiated_device = Some(device_id);
                let latest_seq = ctx.with_store(|store| Ok(store.latest_sync_seq()?)).await?;
                write_frame(
                    send,
                    &SyncFrame::HelloAck {
                        protocol_version: WIRE_PROTOCOL_VERSION,
                        device_id: ctx.device_id.clone(),
                        latest_seq,
                    },
                )
                .await?;
            }
            SyncFrame::PullOps {
                after_seq, max_ops, ..
            } => {
                let Some(ref peer_dev) = *negotiated_device else {
                    return Err(SyncError::Wire("Hello required before PullOps".into()));
                };
                let cap = max_ops.clamp(1, MAX_OPS_PER_BATCH) as usize;
                // Bind exclusion strictly to the peer's negotiated device_id (and skip when equal
                // to local device_id so devices never accidentally suppress their own ops).
                let exclude = (peer_dev != &ctx.device_id).then(|| peer_dev.as_str().to_owned());
                let OutgoingBatch {
                    ops_json,
                    inline_blobs,
                    inline_thumbs,
                    has_more,
                    next_seq,
                } = ctx
                    .with_store(move |store| {
                        collect_outgoing_batch(store, after_seq, exclude.as_deref(), cap)
                    })
                    .await?;
                *total_moved_bytes += payload_bytes(&ops_json, &inline_blobs, &inline_thumbs);
                write_frame(
                    send,
                    &SyncFrame::OpsBatch {
                        ops_json,
                        inline_blobs,
                        inline_thumbs,
                        has_more,
                        next_seq,
                    },
                )
                .await?;
            }
            SyncFrame::PushOps {
                ops_json,
                inline_blobs,
                inline_thumbs,
            } => {
                if negotiated_device.is_none() {
                    return Err(SyncError::Wire("Hello required before PushOps".into()));
                }
                if ops_json.len() > MAX_OPS_PER_BATCH as usize {
                    return Err(SyncError::Wire(format!(
                        "PushOps batch length {} exceeds cap {}",
                        ops_json.len(),
                        MAX_OPS_PER_BATCH
                    )));
                }
                let batch_bytes = payload_bytes(&ops_json, &inline_blobs, &inline_thumbs);
                pushed_bytes += batch_bytes;
                *total_moved_bytes += batch_bytes;
                if pushed_bytes > ctx.limits.pass_bytes {
                    return Err(SyncError::Wire(format!(
                        "more than {} MiB pushed over one connection",
                        ctx.limits.pass_bytes / (1024 * 1024)
                    )));
                }
                let ops = decode_ops_json(&ops_json)?;
                let rid = remote_id.to_owned();
                let (applied, ignored, max_seq) = ctx
                    .with_store(move |store| {
                        let clock = SystemClock;
                        let batch = apply_received_batch(
                            store,
                            &ops,
                            &inline_blobs,
                            &inline_thumbs,
                            &clock,
                        )?;
                        // Never advance `last_pulled_seq` on `PushOps`: our own next pull covers
                        // the same operations and fetches any text that did not fit in the batch.
                        store.update_peer_cursors(&rid, None, None, clock.now_unix_ms())?;
                        Ok((batch.applied, batch.ignored, batch.max_seq))
                    })
                    .await?;
                if applied > 0 {
                    ctx.notify_mutated();
                }
                write_frame(
                    send,
                    &SyncFrame::PushAck {
                        applied,
                        ignored,
                        max_seq,
                    },
                )
                .await?;
            }
            SyncFrame::Fetch(req) => {
                if negotiated_device.is_none() {
                    return Err(SyncError::Wire("Hello required before Fetch".into()));
                }
                serve_fetch(remote_id, send, ctx, &req).await?;
            }
            SyncFrame::InboxRequest(req) => {
                let resp = run_inbox_rpc_off_executor(ctx, req).await?;
                write_frame(send, &SyncFrame::InboxResponse(resp)).await?;
                return Ok(());
            }
            _ => return Err(SyncError::Wire("unexpected request frame".into())),
        }
    }
    Ok(())
}

/// Runs a complete bidirectional sync pass (Hello -> Pull missed ops -> Push new local ops) with
/// one paired peer on a dedicated connection.
pub async fn sync_with_peer(
    endpoint: &Endpoint,
    peer: &SyncPeerRecord,
    ctx: &SyncContext,
) -> Result<PeerSyncReport, SyncError> {
    let mut session = Session::open(endpoint, peer, &ctx.device_id).await?;
    let result = exchange_ops(&mut session, peer, ctx).await;
    if result.is_ok() {
        drop(session.send.finish());
    }
    result
        .map(|outcome| outcome.report)
        .map_err(|err| session.explain(err.into_sync_error()))
}

/// Runs a bidirectional sync pass reusing a warm pooled QUIC connection when available, evicting
/// and retrying once on a fresh connection after transport/stream errors.
pub(crate) async fn sync_with_peer_pooled(
    endpoint: &Endpoint,
    peer: &SyncPeerRecord,
    ctx: &SyncContext,
    pool: &SessionPool,
) -> Result<SyncOutcome, SyncError> {
    let peer_endpoint_id: EndpointId = peer
        .endpoint_id
        .parse()
        .map_err(|e| SyncError::InvalidTicket(format!("invalid peer endpoint_id: {e}")))?;
    if !peer.is_active() {
        pool.evict(peer_endpoint_id);
        return Err(SyncError::UnauthorizedPeer {
            peer_id: peer.endpoint_id.clone(),
        });
    }

    if let Some((conn, device_id)) = pool.get(peer_endpoint_id) {
        let stable_id = conn.stable_id();
        match Session::from_pooled(conn, device_id, peer.name.clone()).await {
            Ok(mut session) => match exchange_ops(&mut session, peer, ctx).await {
                Ok(outcome) => {
                    drop(session.send.finish());
                    return Ok(outcome);
                }
                Err(ExchangeError::Fatal(err)) => {
                    pool.evict_if_match(peer_endpoint_id, stable_id);
                    return Err(session.explain(err));
                }
                Err(ExchangeError::Transport(_)) => {
                    pool.evict_if_match(peer_endpoint_id, stable_id);
                }
            },
            Err(ExchangeError::Fatal(err)) => {
                pool.evict_if_match(peer_endpoint_id, stable_id);
                return Err(err);
            }
            Err(ExchangeError::Transport(_)) => {
                pool.evict_if_match(peer_endpoint_id, stable_id);
            }
        }
    }

    let mut session = Session::open(endpoint, peer, &ctx.device_id).await?;
    match exchange_ops(&mut session, peer, ctx).await {
        Ok(outcome) => {
            drop(session.send.finish());
            let conn = session.keep_alive();
            pool.insert(peer_endpoint_id, conn, session.device_id.clone());
            Ok(outcome)
        }
        Err(err) => Err(session.explain(err.into_sync_error())),
    }
}

async fn run_inbox_rpc_off_executor(
    ctx: &SyncContext,
    request: InboxRpcRequest,
) -> Result<InboxRpcResponse, SyncError> {
    let store = Arc::clone(&ctx.store);
    let device_name = ctx.device_name.clone();
    let probe_cb = ctx.inbox_probe.clone();
    tokio::task::spawn_blocking(move || {
        let probe = if matches!(request, InboxRpcRequest::RevokeToken { .. }) {
            (false, None)
        } else if let Some(cb) = probe_cb {
            let guard = store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cb(&guard)
        } else {
            // Read persisted URL and listen port briefly under the store lock, then run TCP /
            // subprocess probes outside the lock so SQLite writers never block. Skip the 2 s
            // `tailscale` subprocess completely when the local inbox is not listening.
            let (configured_url, listen_port) = {
                let guard = store
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let url = guard.get_inbox_public_url().ok().flatten();
                let port = local_inbox_port(&guard);
                (url, port)
            };
            let running = is_local_inbox_listening(listen_port);
            let public_url = if running && configured_url.is_none() {
                detect_tailscale_serve_url(listen_port)
            } else {
                configured_url
            };
            (running, public_url)
        };
        let mut guard = store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        handle_local_inbox_rpc(&mut guard, &device_name, request, &probe)
    })
    .await
    .map_err(|e| SyncError::Wire(format!("blocking inbox RPC task panicked: {e}")))
}

struct CloseOnDrop {
    conn: Connection,
    reason: &'static [u8],
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.conn.close(VarInt::from_u32(0), self.reason);
    }
}

fn unsupported_inbox_peer_error(peer_name: &str) -> SyncError {
    SyncError::Wire(format!(
        "{peer_name} runs an older version of Shelf that does not support phone setup over sync. Update Shelf on {peer_name}"
    ))
}

fn friendly_inbox_peer_error(peer_name: &str, err: SyncError) -> SyncError {
    match &err {
        SyncError::Wire(msg)
            if msg.contains("decode failed")
                || msg.contains("unexpected request frame")
                || msg.contains("unknown variant") =>
        {
            unsupported_inbox_peer_error(peer_name)
        }
        _ => err,
    }
}

/// Sends a single [`InboxRpcRequest`] to an authorized peer over a dedicated, unpooled,
/// short-lived QUIC connection bounded by [`INBOX_RPC_TIMEOUT`] and [`INBOX_RPC_MAX_FRAME_BYTES`].
///
/// Never touches [`SessionPool`] and never retries after writing the request, so mutating calls
/// (`CreateToken`, `RevokeToken`) are strictly single-attempt and cannot disrupt warm clip sync.
pub(crate) async fn call_peer_inbox_direct(
    endpoint: &Endpoint,
    peer: &SyncPeerRecord,
    request: InboxRpcRequest,
) -> Result<InboxRpcResponse, SyncError> {
    if !peer.is_active() {
        return Err(SyncError::UnauthorizedPeer {
            peer_id: peer.endpoint_id.clone(),
        });
    }
    let conn = connect_to_peer(endpoint, peer).await?;
    let guard = CloseOnDrop {
        conn,
        reason: b"inbox-rpc-done",
    };
    let (mut send, mut recv) = guard.conn.open_bi().await.map_err(|err| {
        if close_code(&guard.conn) == Some(APP_ERR_PROTOCOL) {
            return unsupported_inbox_peer_error(&peer.name);
        }
        explain_close(&guard.conn, &peer.name)
            .unwrap_or_else(|| SyncError::Connection(format!("open_bi failed: {err}")))
    })?;

    let frame = SyncFrame::InboxRequest(request);
    tokio::time::timeout(INBOX_RPC_TIMEOUT, write_frame(&mut send, &frame))
        .await
        .map_err(|_| {
            explain_close(&guard.conn, &peer.name)
                .unwrap_or_else(|| SyncError::Wire("inbox RPC write timed out".into()))
        })?
        .map_err(|err| explain_close(&guard.conn, &peer.name).unwrap_or(err))?;
    drop(send.finish());

    let reply = tokio::time::timeout(
        INBOX_RPC_TIMEOUT,
        read_frame(&mut recv, INBOX_RPC_MAX_FRAME_BYTES),
    )
    .await
    .map_err(|_| {
        explain_close(&guard.conn, &peer.name)
            .unwrap_or_else(|| SyncError::Wire("inbox RPC timed out waiting for response".into()))
    })?
    .map_err(|err| {
        if close_code(&guard.conn) == Some(APP_ERR_PROTOCOL) {
            return unsupported_inbox_peer_error(&peer.name);
        }
        explain_close(&guard.conn, &peer.name).unwrap_or(err)
    })?
    .ok_or_else(|| {
        if close_code(&guard.conn) == Some(APP_ERR_PROTOCOL) {
            return unsupported_inbox_peer_error(&peer.name);
        }
        explain_close(&guard.conn, &peer.name).unwrap_or_else(|| {
            SyncError::Wire("peer closed stream before answering inbox RPC".into())
        })
    })?;

    match reply {
        SyncFrame::InboxResponse(resp) => Ok(resp),
        SyncFrame::Error { message } => Err(friendly_inbox_peer_error(
            &peer.name,
            SyncError::Wire(message),
        )),
        _ => Err(SyncError::Wire("expected InboxResponse".into())),
    }
}

async fn flush_peer_cursors(
    ctx: &SyncContext,
    peer_id: &str,
    pulled: Option<i64>,
    pushed: Option<i64>,
) -> Result<(), ExchangeError> {
    let peer_id_owned = peer_id.to_owned();
    ctx.with_store(move |store| {
        store.update_peer_cursors(&peer_id_owned, pulled, pushed, SystemClock.now_unix_ms())?;
        Ok(())
    })
    .await
    .map_err(ExchangeError::Fatal)
}

async fn exchange_ops(
    session: &mut Session,
    peer: &SyncPeerRecord,
    ctx: &SyncContext,
) -> Result<SyncOutcome, ExchangeError> {
    let remote_device_id = session.device_id.clone();
    let mut report = PeerSyncReport {
        endpoint_id: peer.endpoint_id.clone(),
        name: peer.name.clone(),
        pulled_applied: 0,
        pulled_ignored: 0,
        pushed_ops: 0,
        inline_blobs_received: 0,
        inline_thumbs_received: 0,
        note: None,
    };
    let mut moved_bytes: u64 = 0;

    let distinct_device_ids = remote_device_id != ctx.device_id;
    let mut pulled_cursor = peer.last_pulled_seq;
    let mut pushed_cursor = peer.last_pushed_seq;
    let mut pending_pulled: Option<i64> = None;
    let mut pending_pushed: Option<i64> = None;
    let mut pushed_bytes: u64 = 0;
    let mut budget = Budget::new(ctx.limits);
    let in_parts = || {
        let mib = ctx.limits.pass_bytes / (1024 * 1024);
        let name = &peer.name;
        Some(format!(
            "{name} has more than {mib} MiB waiting, so it is coming in parts"
        ))
    };

    // Collect the first outgoing batch before touching the wire (1 spawn_blocking call).
    let first_exclude = distinct_device_ids.then(|| remote_device_id.as_str().to_owned());
    let first_out = ctx
        .with_store(move |store| {
            collect_outgoing_batch(
                store,
                pushed_cursor,
                first_exclude.as_deref(),
                MAX_OPS_PER_BATCH as usize,
            )
        })
        .await
        .map_err(ExchangeError::Fatal)?;
    let first_out_bytes = payload_bytes(
        &first_out.ops_json,
        &first_out.inline_blobs,
        &first_out.inline_thumbs,
    );
    let pipelining = !first_out.ops_json.is_empty()
        && first_out_bytes <= PIPELINE_MAX_BYTES
        && first_out_bytes <= ctx.limits.pass_bytes;

    let (mut preloaded_push, mut pipelined_turn, mut pipelined_has_more) = if pipelining {
        let has_more = first_out.has_more;
        (None, Some(first_out), Some(has_more))
    } else {
        (Some(first_out), None, None)
    };

    // 2. Pull missed remote ops since `last_pulled_seq` (pipelining first small PushOps when ready)
    let mut pull_batches: u32 = 0;
    'pull: loop {
        let sent_pipelined = pipelined_turn.take();
        write_frame(
            &mut session.send,
            &SyncFrame::PullOps {
                after_seq: pulled_cursor,
                max_ops: MAX_OPS_PER_BATCH,
                exclude_device: distinct_device_ids.then(|| ctx.device_id.clone()),
            },
        )
        .await
        .map_err(|err| classify_conn_error(&session.conn, &peer.name, err))?;

        let pipelined_meta = if let Some(out) = sent_pipelined {
            let count = u32::try_from(out.ops_json.len()).unwrap_or(0);
            write_frame(
                &mut session.send,
                &SyncFrame::PushOps {
                    ops_json: out.ops_json,
                    inline_blobs: out.inline_blobs,
                    inline_thumbs: out.inline_thumbs,
                },
            )
            .await
            .map_err(|err| classify_conn_error(&session.conn, &peer.name, err))?;
            Some((count, out.next_seq))
        } else {
            None
        };

        let (ops_json, inline_blobs, inline_thumbs, has_more, next_seq) =
            match expect_frame(&mut session.recv).await {
                Ok(SyncFrame::OpsBatch {
                    ops_json,
                    inline_blobs,
                    inline_thumbs,
                    has_more,
                    next_seq,
                }) => (ops_json, inline_blobs, inline_thumbs, has_more, next_seq),
                Ok(SyncFrame::Error { message }) => {
                    return Err(ExchangeError::Fatal(SyncError::Wire(message)));
                }
                Ok(_) => {
                    return Err(ExchangeError::Fatal(SyncError::Wire(
                        "expected OpsBatch".into(),
                    )));
                }
                Err(err) => return Err(classify_conn_error(&session.conn, &peer.name, err)),
            };

        // Drain the pipelined PushAck before applying OpsBatch so `receive_part` never reads it.
        if let Some((push_count, push_next_seq)) = pipelined_meta {
            match expect_frame(&mut session.recv).await {
                Ok(SyncFrame::PushAck { .. }) => {
                    report.pushed_ops += push_count;
                    pushed_bytes += first_out_bytes;
                    moved_bytes += first_out_bytes;
                    if push_next_seq > pushed_cursor {
                        pushed_cursor = push_next_seq;
                        pending_pushed = Some(push_next_seq);
                    }
                }
                Ok(SyncFrame::Error { message }) => {
                    return Err(ExchangeError::Fatal(SyncError::Wire(message)));
                }
                Ok(_) => {
                    return Err(ExchangeError::Fatal(SyncError::Wire(
                        "expected PushAck".into(),
                    )));
                }
                Err(err) => return Err(classify_conn_error(&session.conn, &peer.name, err)),
            }
        }

        report.inline_blobs_received += u32::try_from(inline_blobs.len()).unwrap_or(0);
        report.inline_thumbs_received += u32::try_from(inline_thumbs.len()).unwrap_or(0);

        if ops_json.len() > MAX_OPS_PER_BATCH as usize {
            return Err(ExchangeError::Fatal(SyncError::Wire(
                "peer OpsBatch exceeded MAX_OPS_PER_BATCH".into(),
            )));
        }

        if next_seq < pulled_cursor || (has_more && next_seq == pulled_cursor) {
            return Err(ExchangeError::Fatal(SyncError::Wire(
                "peer returned a stuck OpsBatch".into(),
            )));
        }

        let batch_bytes = payload_bytes(&ops_json, &inline_blobs, &inline_thumbs);
        moved_bytes += batch_bytes;
        budget.start_batch(batch_bytes);
        let ops = decode_ops_json(&ops_json).map_err(ExchangeError::Fatal)?;
        let batch = ctx
            .with_store(move |store| {
                apply_received_batch(store, &ops, &inline_blobs, &inline_thumbs, &SystemClock)
            })
            .await
            .map_err(ExchangeError::Fatal)?;
        report.pulled_applied += batch.applied;
        report.pulled_ignored += batch.ignored;
        if batch.applied > 0 {
            ctx.notify_mutated();
        }

        // Text too long for the batch is fetched before the cursor moves, so an interruption
        // replays the batch rather than leaving a clip without its text.
        for (item_id, missing) in batch.eager {
            match budget.take(item_id, missing.byte_size.unwrap_or(0)) {
                Take::Now => {}
                Take::WhenAsked => {
                    report.note = Some(format!(
                        "{} sent more text than Shelf fetches by itself. Open the clip to get it",
                        peer.name
                    ));
                    continue;
                }
                Take::NextPass => {
                    report.note = in_parts();
                    break 'pull;
                }
            }
            match receive_part(ctx, session, item_id, &missing, &mut |_, _| {}).await {
                PartEnd::Lost(err) => {
                    return Err(classify_conn_error(&session.conn, &peer.name, err));
                }
                PartEnd::NotSaved(err) => return Err(ExchangeError::Fatal(err.into())),
                // The other transfer may still fail, so keep the cursor before this batch and
                // retry on the next pass.
                PartEnd::Busy => {
                    report.note = in_parts();
                    break 'pull;
                }
                PartEnd::Stored => {
                    moved_bytes += missing.byte_size.unwrap_or(0);
                }
                PartEnd::DeletedHere => {}
                PartEnd::No(_) | PartEnd::Failed(_) => {
                    report.note = Some(format!(
                        "Some large text from {} could not be fetched. Open the clip to retry",
                        peer.name
                    ));
                }
            }
        }
        if next_seq > pulled_cursor {
            pulled_cursor = next_seq;
            pending_pulled = Some(next_seq);
        }
        pull_batches += 1;
        if pull_batches.is_multiple_of(16) {
            ctx.with_store(|s| {
                s.trim_memory()?;
                Ok(())
            })
            .await
            .map_err(ExchangeError::Fatal)?;
        }

        if !has_more {
            break;
        }
        if budget.is_spent() {
            report.note = in_parts();
            break;
        }
        if let Some(seq) = pending_pulled.take() {
            flush_peer_cursors(ctx, &peer.endpoint_id, Some(seq), pending_pushed.take()).await?;
        }
    }

    // 3. Push any remaining local ops since `last_pushed_seq`
    let mut push_batches: u32 = 0;
    let mut need_push = pipelined_has_more.take().unwrap_or(true);
    while need_push {
        let out = if let Some(cached) = preloaded_push.take()
            && report.pulled_applied == 0
        {
            cached
        } else {
            let exclude = distinct_device_ids.then(|| remote_device_id.as_str().to_owned());
            let cursor_snap = pushed_cursor;
            ctx.with_store(move |store| {
                collect_outgoing_batch(
                    store,
                    cursor_snap,
                    exclude.as_deref(),
                    MAX_OPS_PER_BATCH as usize,
                )
            })
            .await
            .map_err(ExchangeError::Fatal)?
        };
        let OutgoingBatch {
            ops_json,
            inline_blobs,
            inline_thumbs,
            has_more,
            next_seq,
        } = out;
        if !ops_json.is_empty() {
            let batch_bytes = payload_bytes(&ops_json, &inline_blobs, &inline_thumbs);
            pushed_bytes += batch_bytes;
            // The other side would refuse it. The next pass goes on from here.
            if pushed_bytes > ctx.limits.pass_bytes {
                report.note = in_parts();
                break;
            }
            let push_count = u32::try_from(ops_json.len()).unwrap_or(0);
            write_frame(
                &mut session.send,
                &SyncFrame::PushOps {
                    ops_json,
                    inline_blobs,
                    inline_thumbs,
                },
            )
            .await
            .map_err(|err| classify_conn_error(&session.conn, &peer.name, err))?;
            match expect_frame(&mut session.recv).await {
                Ok(SyncFrame::PushAck { .. }) => {
                    report.pushed_ops += push_count;
                    moved_bytes += batch_bytes;
                }
                Ok(SyncFrame::Error { message }) => {
                    return Err(ExchangeError::Fatal(SyncError::Wire(message)));
                }
                Ok(_) => {
                    return Err(ExchangeError::Fatal(SyncError::Wire(
                        "expected PushAck".into(),
                    )));
                }
                Err(err) => return Err(classify_conn_error(&session.conn, &peer.name, err)),
            }
        }
        if next_seq > pushed_cursor {
            pushed_cursor = next_seq;
            pending_pushed = Some(next_seq);
        }
        push_batches += 1;
        if push_batches.is_multiple_of(16) {
            ctx.with_store(|s| {
                s.trim_memory()?;
                Ok(())
            })
            .await
            .map_err(ExchangeError::Fatal)?;
        }
        if !has_more {
            need_push = false;
        } else {
            flush_peer_cursors(
                ctx,
                &peer.endpoint_id,
                pending_pulled.take(),
                pending_pushed.take(),
            )
            .await?;
        }
    }

    // Single coalesced cursor + last_seen_ms update for a normal 1-batch pass.
    flush_peer_cursors(ctx, &peer.endpoint_id, pending_pulled, pending_pushed).await?;

    Ok(SyncOutcome {
        report,
        moved_bytes,
    })
}

/// An open, version-checked stream to one peer. For unpooled sessions (including [`crate::fetch`]),
/// dropping it closes the connection at once so cancellation stops the sender immediately.
pub(crate) struct Session {
    conn: Connection,
    pub(crate) send: SendStream,
    pub(crate) recv: RecvStream,
    pub(crate) device_id: DeviceId,
    peer_name: String,
    close_on_drop: bool,
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.close_on_drop {
            self.conn.close(VarInt::from_u32(0), b"done");
        }
    }
}

impl Session {
    pub(crate) async fn open(
        endpoint: &Endpoint,
        peer: &SyncPeerRecord,
        own_device: &DeviceId,
    ) -> Result<Self, SyncError> {
        if !peer.is_active() {
            return Err(SyncError::UnauthorizedPeer {
                peer_id: peer.endpoint_id.clone(),
            });
        }
        let conn = connect_to_peer(endpoint, peer).await?;
        let (send, recv) = conn.open_bi().await.map_err(|err| {
            explain_close(&conn, &peer.name)
                .unwrap_or_else(|| SyncError::Connection(format!("open_bi failed: {err}")))
        })?;
        let mut session = Self {
            conn,
            send,
            recv,
            device_id: own_device.clone(),
            peer_name: peer.name.clone(),
            close_on_drop: true,
        };
        let hello = SyncFrame::Hello {
            protocol_version: WIRE_PROTOCOL_VERSION,
            device_id: own_device.clone(),
        };
        let reply = match write_frame(&mut session.send, &hello).await {
            Ok(()) => expect_frame(&mut session.recv).await,
            Err(err) => Err(err),
        };
        match reply {
            Ok(SyncFrame::HelloAck {
                protocol_version: WIRE_PROTOCOL_VERSION,
                device_id,
                ..
            }) => {
                session.device_id = device_id;
                Ok(session)
            }
            // The only thing a peer refuses about a well-formed `Hello` is its version.
            Ok(_) => Err(SyncError::VersionMismatch {
                peer: peer.name.clone(),
            }),
            Err(err) => Err(match session.closed_with() {
                Some(APP_ERR_PROTOCOL) => SyncError::VersionMismatch {
                    peer: peer.name.clone(),
                },
                _ => session.explain(err),
            }),
        }
    }

    async fn from_pooled(
        conn: Connection,
        device_id: DeviceId,
        peer_name: String,
    ) -> Result<Self, ExchangeError> {
        let (send, recv) = conn.open_bi().await.map_err(|err| {
            classify_conn_error(
                &conn,
                &peer_name,
                SyncError::Connection(format!("open_bi failed: {err}")),
            )
        })?;
        Ok(Self {
            conn,
            send,
            recv,
            device_id,
            peer_name,
            close_on_drop: false,
        })
    }

    fn keep_alive(&mut self) -> Connection {
        self.close_on_drop = false;
        self.conn.clone()
    }

    fn closed_with(&self) -> Option<VarInt> {
        close_code(&self.conn)
    }

    /// Replaces a broken-stream error with the reason the peer gave for closing, if it gave one.
    pub(crate) fn explain(&self, err: SyncError) -> SyncError {
        explain_close(&self.conn, &self.peer_name).unwrap_or(err)
    }
}

fn classify_conn_error(conn: &Connection, peer_name: &str, err: SyncError) -> ExchangeError {
    if let Some(unauth) = explain_close(conn, peer_name) {
        return ExchangeError::Fatal(unauth);
    }
    if close_code(conn) == Some(APP_ERR_PROTOCOL) {
        return ExchangeError::Fatal(err);
    }
    match err {
        SyncError::UnauthorizedPeer { .. }
        | SyncError::NotApproved { .. }
        | SyncError::VersionMismatch { .. }
        | SyncError::Store(_)
        | SyncError::Io(_)
        | SyncError::Integrity { .. } => ExchangeError::Fatal(err),
        _ => ExchangeError::Transport(err),
    }
}

fn close_code(conn: &Connection) -> Option<VarInt> {
    match conn.close_reason()? {
        ConnectionError::ApplicationClosed(close) => Some(close.error_code),
        _ => None,
    }
}

fn explain_close(conn: &Connection, peer_name: &str) -> Option<SyncError> {
    (close_code(conn)? == APP_ERR_UNAUTHORIZED).then(|| SyncError::NotApproved {
        peer: peer_name.to_owned(),
    })
}

async fn connect_to_peer(
    endpoint: &Endpoint,
    peer: &SyncPeerRecord,
) -> Result<Connection, SyncError> {
    let endpoint_id = peer
        .endpoint_id
        .parse()
        .map_err(|e| SyncError::InvalidTicket(format!("invalid peer endpoint_id: {e}")))?;
    let mut sock_addrs = Vec::with_capacity(peer.addrs.len());
    for raw in &peer.addrs {
        if let Ok(addr) = raw.parse::<SocketAddr>() {
            sock_addrs.push(addr);
        }
    }
    let addr = endpoint_addr_from_parts(endpoint_id, &sock_addrs, peer.relay_url.as_deref())?;
    tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(addr, ALPN_SHELF_SYNC))
        .await
        .map_err(|_| SyncError::Connection(format!("connect to {} timed out", peer.name)))?
        .map_err(|e| SyncError::Connection(format!("connect to {} failed: {e}", peer.name)))
}

async fn expect_frame(recv: &mut RecvStream) -> Result<SyncFrame, SyncError> {
    tokio::time::timeout(RPC_TIMEOUT, read_frame(recv, MAX_FRAME_BYTES))
        .await
        .map_err(|_| SyncError::Wire("timed out waiting for peer frame".into()))??
        .ok_or_else(|| SyncError::Wire("peer closed stream before responding".into()))
}

pub(crate) struct OutgoingBatch {
    pub(crate) ops_json: Vec<(i64, Vec<u8>)>,
    pub(crate) inline_blobs: Vec<InlineBlob>,
    pub(crate) inline_thumbs: Vec<InlineBlob>,
    has_more: bool,
    /// Every operation up to here was sent or deliberately withheld.
    pub(crate) next_seq: i64,
}

fn payload_bytes(ops: &[(i64, Vec<u8>)], blobs: &[InlineBlob], thumbs: &[InlineBlob]) -> u64 {
    let ops = ops.iter().map(|(_, json)| json.len() as u64);
    let content = blobs.iter().chain(thumbs).map(|b| b.bytes.len() as u64);
    ops.chain(content).sum()
}

pub(crate) fn decode_ops_json(raw: &[(i64, Vec<u8>)]) -> Result<Vec<(i64, SyncOp)>, SyncError> {
    let mut out = Vec::with_capacity(raw.len());
    for (seq, bytes) in raw {
        let op: SyncOp = serde_json::from_slice(bytes)
            .map_err(|e| SyncError::Wire(format!("decode sync_op json failed: {e}")))?;
        out.push((*seq, op));
    }
    Ok(out)
}

/// Whether a representation crosses by itself rather than waiting to be asked for.
fn crosses_by_itself(rep: &RepresentationMeta) -> bool {
    let is_text = rep.mime.starts_with("text/")
        || matches!(rep.mime.as_str(), "application/json" | "application/xml");
    rep.byte_size <= EAGER_MAX_BYTES || (is_text && rep.byte_size <= EAGER_TEXT_MAX_BYTES)
}

pub(crate) fn collect_outgoing_batch(
    store: &ShelfStore,
    after_seq: i64,
    exclude_device: Option<&str>,
    limit: usize,
) -> Result<OutgoingBatch, SyncError> {
    let candidates = store.sync_ops_for_peer_since(after_seq, exclude_device, limit + 1)?;
    let mut batch = OutgoingBatch {
        ops_json: Vec::with_capacity(candidates.len().min(limit)),
        inline_blobs: Vec::new(),
        inline_thumbs: Vec::new(),
        has_more: candidates.len() > limit,
        next_seq: after_seq,
    };
    let mut seen_blobs = HashSet::new();
    let mut seen_thumbs = HashSet::new();
    let mut used: usize = 0;

    for (seq, op) in candidates.into_iter().take(limit) {
        // Once a clip is deleted, the deletion is all another device may learn about it.
        if !matches!(op.kind, SyncOpKind::TombstoneItem { .. }) {
            // A delete that can still be undone holds nothing up: undoing it gives these
            // operations a new place at the end of the journal.
            if store.share_state(op.item_id)? != ShareState::Active {
                batch.next_seq = seq;
                continue;
            }
        }

        // Serialise each op once and reuse the encoded JSON bytes on the wire.
        let op_bytes = serde_json::to_vec(&op)
            .map_err(|e| SyncError::Wire(format!("encode sync_op json failed: {e}")))?;
        let op_len = op_bytes.len() + 16;
        if !batch.ops_json.is_empty() && used + op_len > MAX_BATCH_PAYLOAD_BYTES {
            batch.has_more = true;
            break;
        }
        let mut budget = MAX_BATCH_PAYLOAD_BYTES.saturating_sub(used + op_len);
        let mut fits = true;
        let mut blobs = Vec::new();
        let mut thumbs = Vec::new();
        if let SyncOpKind::InsertItem { item } = &op.kind {
            // Attach compact thumbnails (preview first, then app icon) before any blob consumes
            // the batch payload budget.
            let preview = match item.details.thumb_hash() {
                Some(hash) if store.has_preview(op.item_id, hash)? => Some(hash),
                _ => None,
            };
            let icon = item.source_app.as_ref().and_then(|app| app.icon_hash);
            let pictures = preview.into_iter().chain(icon);
            for hash in pictures.filter(|hash| !seen_thumbs.contains(hash)) {
                if let Some(bytes) = store.blobs().get_thumb(hash)?
                    && bytes.len() as u64 <= EAGER_MAX_BYTES
                {
                    match budget.checked_sub(bytes.len() + 40) {
                        Some(left) => {
                            budget = left;
                            thumbs.push(InlineBlob { hash, bytes });
                        }
                        None => fits = false,
                    }
                }
            }
            for rep in item.representations.iter().filter(|rep| {
                rep.byte_size <= EAGER_MAX_BYTES && !seen_blobs.contains(&rep.blob_hash)
            }) {
                // The clip names this content. Whether it may pass it on is for the store to say.
                let part = ContentPart::Blob(rep.blob_hash);
                if store.grant(op.item_id, part)?.is_err() {
                    continue;
                }
                let size = usize::try_from(rep.byte_size).unwrap_or(usize::MAX);
                match budget.checked_sub(size.saturating_add(40)) {
                    Some(left) => {
                        if let Some((bytes, false)) =
                            store.content_prefix(op.item_id, rep.blob_hash, size)?
                        {
                            budget = left;
                            blobs.push(InlineBlob {
                                hash: rep.blob_hash,
                                bytes,
                            });
                        }
                    }
                    None => fits = false,
                }
            }
        }
        // Start the next batch with this operation, unless it is too big for any batch. Then the
        // receiver fetches whatever was left out.
        if !fits && !batch.ops_json.is_empty() {
            batch.has_more = true;
            break;
        }

        used = MAX_BATCH_PAYLOAD_BYTES - budget;
        seen_blobs.extend(blobs.iter().map(|b| b.hash));
        seen_thumbs.extend(thumbs.iter().map(|t| t.hash));
        batch.inline_blobs.append(&mut blobs);
        batch.inline_thumbs.append(&mut thumbs);
        batch.next_seq = seq;
        batch.ops_json.push((seq, op_bytes));
    }
    Ok(batch)
}

pub(crate) struct ReceivedBatch {
    applied: u32,
    ignored: u32,
    max_seq: i64,
    /// Content that crosses by itself but did not come with the batch.
    eager: Vec<(ItemId, MissingPart)>,
}

/// Checks inline content against the digests it was sent under, and readies it for the store. What
/// `stage` will not have is left out: a clip without its thumbnail is better than no clip.
fn stage_inline(
    supplied: &[InlineBlob],
    stage: impl Fn(&[u8]) -> Result<Option<StagedFile>, StoreError>,
) -> Result<Vec<StagedFile>, SyncError> {
    supplied
        .iter()
        .filter_map(|blob| {
            if blob.bytes.len() as u64 > EAGER_MAX_BYTES {
                return Some(Err(SyncError::Wire("inline content is too large".into())));
            }
            let staged = stage(&blob.bytes).map_err(SyncError::from).transpose()?;
            Some(staged.and_then(|staged| {
                if staged.hash() == blob.hash {
                    Ok(staged)
                } else {
                    Err(SyncError::Integrity {
                        expected: blob.hash.to_hex(),
                    })
                }
            }))
        })
        .collect()
}

pub(crate) fn apply_received_batch(
    store: &mut ShelfStore,
    ops: &[(i64, SyncOp)],
    inline_blobs: &[InlineBlob],
    inline_thumbs: &[InlineBlob],
    clock: &dyn Clock,
) -> Result<ReceivedBatch, SyncError> {
    let mut arrived = stage_inline(inline_blobs, |raw| store.blobs().stage_blob(raw).map(Some))?;
    arrived.extend(stage_inline(inline_thumbs, |webp| {
        Ok(store.blobs().stage_thumb(webp.to_vec()))
    })?);
    let outcome = store.apply_remote_sync_ops_batch(ops, &arrived, clock)?;
    Ok(ReceivedBatch {
        applied: outcome.applied,
        ignored: outcome.ignored,
        max_seq: outcome.max_seq,
        eager: outcome
            .still_missing
            .into_iter()
            .filter(|(_, rep)| crosses_by_itself(rep))
            .map(|(id, rep)| {
                let missing = MissingPart {
                    part: ContentPart::Blob(rep.blob_hash),
                    byte_size: Some(rep.byte_size),
                };
                (id, missing)
            })
            .collect(),
    })
}
