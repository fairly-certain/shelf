//! Bidirectional sync protocol engine: peer allowlist enforcement, per-stream revocation checks,
//! `Hello`-gated protocol negotiation, single-transaction HLC batch reconciliation, bounded eager
//! blob/thumbnail bundling, lazy on-demand BLAKE3-verified blob fetch, and non-blocking SQLite I/O.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iroh::Endpoint;
use iroh::endpoint::{Connection, RecvStream, SendStream, VarInt};
use serde::{Deserialize, Serialize};
use shelf_core::{Clock, SystemClock, hash_bytes};
use shelf_protocol::{
    BlobRequest, ClipItem, ContentHash, DeviceId, FetchState, ItemDetails, ItemId, SyncOp,
    SyncOpKind,
};
use shelf_store::{ShelfStore, SyncPeerRecord};

use crate::SyncError;
use crate::endpoint::{
    ALPN_SHELF_SYNC_V1, APP_ERR_PROTOCOL, APP_ERR_UNAUTHORIZED, APP_ERR_ZERO_RTT_REJECTED,
};
use crate::ticket::endpoint_addr_from_parts;
use crate::wire::{
    INLINE_BLOB_MAX_BYTES, INLINE_THUMB_MAX_BYTES, InlineBlob, MAX_BATCH_PAYLOAD_BYTES,
    MAX_FETCH_BLOB_BYTES, MAX_OPS_PER_BATCH, SyncFrame, WIRE_PROTOCOL_VERSION, read_frame,
    write_frame,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RPC_TIMEOUT: Duration = Duration::from_secs(15);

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
    pub on_remote_mutation: Option<MutationCallback>,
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
}

async fn is_peer_authorized(ctx: &SyncContext, remote_id: &str) -> Result<bool, SyncError> {
    let rid = remote_id.to_owned();
    ctx.with_store(move |store| Ok(store.get_sync_peer(&rid)?.is_some_and(|peer| !peer.revoked)))
        .await
}

/// Handles one incoming authenticated Iroh QUIC connection from a remote peer.
pub async fn handle_incoming_connection(
    conn: Connection,
    ctx: SyncContext,
) -> Result<(), SyncError> {
    let remote_id = conn.remote_id().to_string();
    if !is_peer_authorized(&ctx, &remote_id).await? {
        conn.close(APP_ERR_UNAUTHORIZED, b"unauthorized peer");
        return Err(SyncError::UnauthorizedPeer { peer_id: remote_id });
    }

    loop {
        let (mut send, mut recv) = match conn.accept_bi().await {
            Ok(pair) => pair,
            Err(_) => break,
        };
        if recv.is_0rtt() {
            conn.close(APP_ERR_ZERO_RTT_REJECTED, b"0-rtt rejected");
            return Err(SyncError::Wire("rejected 0-rtt stream".into()));
        }
        // Re-check revocation on every new stream so revoking one peer closes open sessions.
        if !is_peer_authorized(&ctx, &remote_id).await? {
            conn.close(APP_ERR_UNAUTHORIZED, b"peer revoked");
            return Err(SyncError::UnauthorizedPeer { peer_id: remote_id });
        }
        match handle_bidi_stream(&remote_id, &mut send, &mut recv, &ctx).await {
            Ok(()) => {
                drop(send.finish());
            }
            Err(SyncError::UnauthorizedPeer { peer_id }) => {
                drop(send.finish());
                conn.close(APP_ERR_UNAUTHORIZED, b"peer revoked");
                return Err(SyncError::UnauthorizedPeer { peer_id });
            }
            Err(err) => {
                drop(
                    write_frame(
                        &mut send,
                        &SyncFrame::Error {
                            message: err.to_string(),
                        },
                    )
                    .await,
                );
                drop(send.finish());
                conn.close(APP_ERR_PROTOCOL, b"protocol error");
                return Err(err);
            }
        }
    }
    Ok(())
}

async fn handle_bidi_stream(
    remote_id: &str,
    send: &mut SendStream,
    recv: &mut RecvStream,
    ctx: &SyncContext,
) -> Result<(), SyncError> {
    let mut negotiated_device: Option<DeviceId> = None;

    while let Some(frame) = tokio::time::timeout(RPC_TIMEOUT, read_frame(recv))
        .await
        .map_err(|_| SyncError::Wire("incoming stream timed out".into()))??
    {
        if !is_peer_authorized(ctx, remote_id).await? {
            return Err(SyncError::UnauthorizedPeer {
                peer_id: remote_id.to_owned(),
            });
        }

        match frame {
            SyncFrame::Hello {
                protocol_version,
                device_id,
            } => {
                if protocol_version != WIRE_PROTOCOL_VERSION {
                    write_frame(
                        send,
                        &SyncFrame::Error {
                            message: format!("unsupported protocol version {protocol_version}"),
                        },
                    )
                    .await?;
                    return Err(SyncError::Wire(format!(
                        "unsupported protocol version {protocol_version}"
                    )));
                }
                negotiated_device = Some(device_id);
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
                let Some(ref peer_dev) = negotiated_device else {
                    return Err(SyncError::Wire("Hello required before PullOps".into()));
                };
                let cap = max_ops.clamp(1, MAX_OPS_PER_BATCH) as usize;
                // Bind exclusion strictly to the peer's negotiated device_id (and skip when equal
                // to local device_id so devices never accidentally suppress their own ops).
                let exclude = (peer_dev != &ctx.device_id).then(|| peer_dev.as_str().to_owned());
                let batch = ctx
                    .with_store(move |store| {
                        build_ops_batch(store, after_seq, exclude.as_deref(), cap)
                    })
                    .await?;
                write_frame(send, &batch).await?;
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
                let ops = decode_ops_json(&ops_json)?;
                let rid = remote_id.to_owned();
                let (applied, ignored, max_seq) = ctx
                    .with_store(move |store| {
                        let clock = SystemClock;
                        let (a, i, m) = apply_received_batch(
                            store,
                            &ops,
                            &inline_blobs,
                            &inline_thumbs,
                            &clock,
                        )?;
                        // Never advance `last_pulled_seq` on `PushOps` (prevents out-of-order
                        // gaps); only refresh `last_seen_ms`.
                        store.update_peer_cursors(&rid, None, None, clock.now_unix_ms())?;
                        Ok((a, i, m))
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
            SyncFrame::FetchBlob(req) => {
                if negotiated_device.is_none() {
                    return Err(SyncError::Wire("Hello required before FetchBlob".into()));
                }
                let capped_max = req.max_bytes.min(MAX_FETCH_BLOB_BYTES);
                let cap_usize = usize::try_from(capped_max).unwrap_or(0);
                let blob_hash = req.blob_hash;
                let bytes = ctx
                    .with_store(move |store| {
                        if !store.is_blob_shareable(blob_hash)? {
                            return Ok(None);
                        }
                        match store.blobs().get_blob_prefix(blob_hash, cap_usize)? {
                            Some((raw, false)) => Ok(Some(raw)),
                            _ => Ok(None),
                        }
                    })
                    .await?;
                write_frame(
                    send,
                    &SyncFrame::BlobData {
                        hash: blob_hash,
                        bytes,
                    },
                )
                .await?;
            }
            other => {
                write_frame(
                    send,
                    &SyncFrame::Error {
                        message: format!("unexpected request frame: {other:?}"),
                    },
                )
                .await?;
                return Err(SyncError::Wire("unexpected request frame".into()));
            }
        }
    }
    Ok(())
}

/// Runs a complete bidirectional sync pass (Hello -> Pull missed ops -> Push new local ops) with
/// one paired peer.
pub async fn sync_with_peer(
    endpoint: &Endpoint,
    peer: &SyncPeerRecord,
    ctx: &SyncContext,
) -> Result<PeerSyncReport, SyncError> {
    if peer.revoked {
        return Err(SyncError::UnauthorizedPeer {
            peer_id: peer.endpoint_id.clone(),
        });
    }
    let conn = connect_to_peer(endpoint, peer).await?;
    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .map_err(|e| SyncError::Connection(format!("open_bi failed: {e}")))?;

    // 1. Handshake
    let remote_device_id = perform_hello(&mut send, &mut recv, &ctx.device_id).await?;

    let mut report = PeerSyncReport {
        endpoint_id: peer.endpoint_id.clone(),
        name: peer.name.clone(),
        pulled_applied: 0,
        pulled_ignored: 0,
        pushed_ops: 0,
        inline_blobs_received: 0,
        inline_thumbs_received: 0,
    };

    // 2. Pull missed remote ops since `last_pulled_seq`
    let distinct_device_ids = remote_device_id != ctx.device_id;
    let mut pulled_cursor = peer.last_pulled_seq;
    loop {
        write_frame(
            &mut send,
            &SyncFrame::PullOps {
                after_seq: pulled_cursor,
                max_ops: MAX_OPS_PER_BATCH,
                exclude_device: distinct_device_ids.then(|| ctx.device_id.clone()),
            },
        )
        .await?;
        let (ops_json, inline_blobs, inline_thumbs, has_more) =
            match expect_frame(&mut recv).await? {
                SyncFrame::OpsBatch {
                    ops_json,
                    inline_blobs,
                    inline_thumbs,
                    has_more,
                } => (ops_json, inline_blobs, inline_thumbs, has_more),
                SyncFrame::Error { message } => return Err(SyncError::Wire(message)),
                other => {
                    return Err(SyncError::Wire(format!("expected OpsBatch, got {other:?}")));
                }
            };

        report.inline_blobs_received += u32::try_from(inline_blobs.len()).unwrap_or(0);
        report.inline_thumbs_received += u32::try_from(inline_thumbs.len()).unwrap_or(0);

        if ops_json.is_empty() {
            if has_more {
                return Err(SyncError::Wire(
                    "peer returned empty OpsBatch with has_more=true".into(),
                ));
            }
            break;
        }
        if ops_json.len() > MAX_OPS_PER_BATCH as usize {
            return Err(SyncError::Wire(
                "peer OpsBatch exceeded MAX_OPS_PER_BATCH".into(),
            ));
        }

        let ops = decode_ops_json(&ops_json)?;
        let peer_id_owned = peer.endpoint_id.clone();
        let (applied, ignored, max_seq) = ctx
            .with_store(move |store| {
                let clock = SystemClock;
                let (a, i, m) =
                    apply_received_batch(store, &ops, &inline_blobs, &inline_thumbs, &clock)?;
                store.update_peer_cursors(&peer_id_owned, Some(m), None, clock.now_unix_ms())?;
                Ok((a, i, m))
            })
            .await?;

        report.pulled_applied += applied;
        report.pulled_ignored += ignored;

        if has_more && max_seq <= pulled_cursor {
            return Err(SyncError::Wire(
                "peer returned non-advancing OpsBatch with has_more=true".into(),
            ));
        }
        pulled_cursor = pulled_cursor.max(max_seq);

        if !has_more {
            break;
        }
    }
    if report.pulled_applied > 0 {
        ctx.notify_mutated();
    }

    // 3. Push new local ops since `last_pushed_seq`
    let mut pushed_cursor = peer.last_pushed_seq;
    loop {
        let exclude = distinct_device_ids.then(|| remote_device_id.as_str().to_owned());
        let cursor_snap = pushed_cursor;
        let OutgoingBatch {
            ops,
            inline_blobs,
            inline_thumbs,
            has_more,
        } = ctx
            .with_store(move |store| {
                collect_outgoing_batch(
                    store,
                    cursor_snap,
                    exclude.as_deref(),
                    MAX_OPS_PER_BATCH as usize,
                )
            })
            .await?;
        if ops.is_empty() {
            break;
        }
        let batch_max_seq = ops
            .iter()
            .map(|(seq, _)| *seq)
            .max()
            .unwrap_or(pushed_cursor);
        let batch_len = u32::try_from(ops.len()).unwrap_or(0);

        let ops_json = encode_ops_json(&ops)?;
        write_frame(
            &mut send,
            &SyncFrame::PushOps {
                ops_json,
                inline_blobs,
                inline_thumbs,
            },
        )
        .await?;
        match expect_frame(&mut recv).await? {
            SyncFrame::PushAck { .. } => {
                pushed_cursor = pushed_cursor.max(batch_max_seq);
                report.pushed_ops += batch_len;
                let peer_id_owned = peer.endpoint_id.clone();
                let next_pushed = pushed_cursor;
                ctx.with_store(move |store| {
                    store.update_peer_cursors(
                        &peer_id_owned,
                        None,
                        Some(next_pushed),
                        SystemClock.now_unix_ms(),
                    )?;
                    Ok(())
                })
                .await?;
            }
            SyncFrame::Error { message } => return Err(SyncError::Wire(message)),
            other => {
                return Err(SyncError::Wire(format!("expected PushAck, got {other:?}")));
            }
        }
        if !has_more {
            break;
        }
    }

    // Update last_seen_ms even when already fully caught up.
    let peer_id_owned = peer.endpoint_id.clone();
    ctx.with_store(move |store| {
        store.update_peer_cursors(&peer_id_owned, None, None, SystemClock.now_unix_ms())?;
        Ok(())
    })
    .await?;

    drop(send.finish());
    conn.close(VarInt::from_u32(0), b"sync-done");
    Ok(report)
}

/// Fetches a single lazily-announced blob by BLAKE3 [`ContentHash`] from `peer` and verifies its
/// cryptographic digest before returning.
pub async fn fetch_blob_from_peer(
    endpoint: &Endpoint,
    peer: &SyncPeerRecord,
    local_device_id: &DeviceId,
    hash: ContentHash,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, SyncError> {
    if peer.revoked {
        return Err(SyncError::UnauthorizedPeer {
            peer_id: peer.endpoint_id.clone(),
        });
    }
    let capped = max_bytes.min(MAX_FETCH_BLOB_BYTES);
    let conn = connect_to_peer(endpoint, peer).await?;
    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .map_err(|e| SyncError::Connection(format!("open_bi failed: {e}")))?;

    let _remote_dev = perform_hello(&mut send, &mut recv, local_device_id).await?;

    write_frame(
        &mut send,
        &SyncFrame::FetchBlob(BlobRequest {
            blob_hash: hash,
            max_bytes: capped,
        }),
    )
    .await?;

    let result = match expect_frame(&mut recv).await? {
        SyncFrame::BlobData {
            hash: resp_hash,
            bytes: Some(bytes),
        } => {
            if resp_hash != hash {
                return Err(SyncError::BlobIntegrityMismatch {
                    expected: hash.to_hex(),
                    actual: resp_hash.to_hex(),
                });
            }
            if bytes.len() as u64 > capped {
                return Err(SyncError::Wire(format!(
                    "blob exceeded requested limit of {capped} bytes"
                )));
            }
            let actual = hash_bytes(&bytes);
            if actual != hash {
                return Err(SyncError::BlobIntegrityMismatch {
                    expected: hash.to_hex(),
                    actual: actual.to_hex(),
                });
            }
            Some(bytes)
        }
        SyncFrame::BlobData { bytes: None, .. } => None,
        SyncFrame::Error { message } => return Err(SyncError::Wire(message)),
        other => {
            return Err(SyncError::Wire(format!("expected BlobData, got {other:?}")));
        }
    };

    drop(send.finish());
    conn.close(VarInt::from_u32(0), b"blob-done");
    Ok(result)
}

async fn perform_hello(
    send: &mut SendStream,
    recv: &mut RecvStream,
    device_id: &DeviceId,
) -> Result<DeviceId, SyncError> {
    write_frame(
        send,
        &SyncFrame::Hello {
            protocol_version: WIRE_PROTOCOL_VERSION,
            device_id: device_id.clone(),
        },
    )
    .await?;
    match expect_frame(recv).await? {
        SyncFrame::HelloAck {
            protocol_version,
            device_id,
            ..
        } if protocol_version == WIRE_PROTOCOL_VERSION => Ok(device_id),
        SyncFrame::Error { message } => Err(SyncError::Wire(message)),
        other => Err(SyncError::Wire(format!("expected HelloAck, got {other:?}"))),
    }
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
    tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(addr, ALPN_SHELF_SYNC_V1))
        .await
        .map_err(|_| SyncError::Connection(format!("connect to {} timed out", peer.name)))?
        .map_err(|e| SyncError::Connection(format!("connect to {} failed: {e}", peer.name)))
}

async fn expect_frame(recv: &mut RecvStream) -> Result<SyncFrame, SyncError> {
    tokio::time::timeout(RPC_TIMEOUT, read_frame(recv))
        .await
        .map_err(|_| SyncError::Wire("timed out waiting for peer frame".into()))??
        .ok_or_else(|| SyncError::Wire("peer closed stream before responding".into()))
}

struct OutgoingBatch {
    ops: Vec<(i64, SyncOp)>,
    inline_blobs: Vec<InlineBlob>,
    inline_thumbs: Vec<InlineBlob>,
    has_more: bool,
}

fn build_ops_batch(
    store: &ShelfStore,
    after_seq: i64,
    exclude_device: Option<&str>,
    limit: usize,
) -> Result<SyncFrame, SyncError> {
    let OutgoingBatch {
        ops,
        inline_blobs,
        inline_thumbs,
        has_more,
    } = collect_outgoing_batch(store, after_seq, exclude_device, limit)?;
    let ops_json = encode_ops_json(&ops)?;
    Ok(SyncFrame::OpsBatch {
        ops_json,
        inline_blobs,
        inline_thumbs,
        has_more,
    })
}

fn encode_ops_json(ops: &[(i64, SyncOp)]) -> Result<Vec<(i64, Vec<u8>)>, SyncError> {
    let mut out = Vec::with_capacity(ops.len());
    for (seq, op) in ops {
        let bytes = serde_json::to_vec(op)
            .map_err(|e| SyncError::Wire(format!("encode sync_op json failed: {e}")))?;
        out.push((*seq, bytes));
    }
    Ok(out)
}

fn decode_ops_json(raw: &[(i64, Vec<u8>)]) -> Result<Vec<(i64, SyncOp)>, SyncError> {
    let mut out = Vec::with_capacity(raw.len());
    for (seq, bytes) in raw {
        let op: SyncOp = serde_json::from_slice(bytes)
            .map_err(|e| SyncError::Wire(format!("decode sync_op json failed: {e}")))?;
        out.push((*seq, op));
    }
    Ok(out)
}

fn collect_outgoing_batch(
    store: &ShelfStore,
    after_seq: i64,
    exclude_device: Option<&str>,
    limit: usize,
) -> Result<OutgoingBatch, SyncError> {
    let candidates = store.sync_ops_for_peer_since(after_seq, exclude_device, limit + 1)?;
    let mut has_more = candidates.len() > limit;
    let take_count = candidates.len().min(limit);

    let mut ops = Vec::with_capacity(take_count);
    let mut seen_blobs = HashSet::new();
    let mut seen_thumbs = HashSet::new();
    let mut inline_blobs = Vec::new();
    let mut inline_thumbs = Vec::new();
    let mut budget_bytes: usize = 0;

    for (idx, (seq, op)) in candidates.into_iter().take(take_count).enumerate() {
        let op_json_len = serde_json::to_vec(&op).map_or(512, |v| v.len());
        let mut op_blobs: Vec<InlineBlob> = Vec::new();
        let mut op_thumbs: Vec<InlineBlob> = Vec::new();
        let mut op_bytes = op_json_len + 16;

        if let SyncOpKind::InsertItem { item } = &op.kind {
            if item.is_local_only {
                continue;
            }
            for rep in &item.representations {
                if rep.byte_size <= INLINE_BLOB_MAX_BYTES
                    && !seen_blobs.contains(&rep.blob_hash)
                    && let Some(bytes) = store.blobs().get_blob(rep.blob_hash)?
                    && bytes.len() as u64 <= INLINE_BLOB_MAX_BYTES
                {
                    op_bytes += bytes.len() + 40;
                    op_blobs.push(InlineBlob {
                        hash: rep.blob_hash,
                        bytes,
                    });
                }
            }
            if let Some(th) = match &item.details {
                ItemDetails::Image(m) => m.thumb_hash,
                ItemDetails::File(m) => m.thumb_hash,
                _ => None,
            } && !seen_thumbs.contains(&th)
                && let Some(bytes) = store.blobs().get_thumb(th)?
                && bytes.len() as u64 <= INLINE_THUMB_MAX_BYTES
            {
                op_bytes += bytes.len() + 40;
                op_thumbs.push(InlineBlob { hash: th, bytes });
            }
            if let Some(ih) = item.source_app.as_ref().and_then(|a| a.icon_hash)
                && !seen_thumbs.contains(&ih)
                && let Some(bytes) = store.blobs().get_thumb(ih)?
                && bytes.len() as u64 <= INLINE_THUMB_MAX_BYTES
            {
                op_bytes += bytes.len() + 40;
                op_thumbs.push(InlineBlob { hash: ih, bytes });
            }
        }

        // Split early if adding this op would exceed the 4 MiB outbound payload budget (always
        // emit at least one op so sync always makes forward progress).
        if idx > 0 && budget_bytes.saturating_add(op_bytes) > MAX_BATCH_PAYLOAD_BYTES {
            has_more = true;
            break;
        }

        budget_bytes = budget_bytes.saturating_add(op_bytes);
        for b in op_blobs {
            if seen_blobs.insert(b.hash) {
                inline_blobs.push(b);
            }
        }
        for t in op_thumbs {
            if seen_thumbs.insert(t.hash) {
                inline_thumbs.push(t);
            }
        }
        ops.push((seq, op));
    }

    Ok(OutgoingBatch {
        ops,
        inline_blobs,
        inline_thumbs,
        has_more,
    })
}

fn collect_referenced_hashes(items: &[ClipItem]) -> (HashSet<ContentHash>, HashSet<ContentHash>) {
    let mut blobs = HashSet::new();
    let mut thumbs = HashSet::new();
    for item in items {
        if item.is_local_only {
            continue;
        }
        for rep in &item.representations {
            blobs.insert(rep.blob_hash);
        }
        if let Some(th) = match &item.details {
            ItemDetails::Image(m) => m.thumb_hash,
            ItemDetails::File(m) => m.thumb_hash,
            _ => None,
        } {
            thumbs.insert(th);
        }
        if let Some(ih) = item.source_app.as_ref().and_then(|a| a.icon_hash) {
            thumbs.insert(ih);
        }
    }
    (blobs, thumbs)
}

fn apply_received_batch(
    store: &mut ShelfStore,
    ops: &[(i64, SyncOp)],
    inline_blobs: &[InlineBlob],
    inline_thumbs: &[InlineBlob],
    clock: &dyn Clock,
) -> Result<(u32, u32, i64), SyncError> {
    // 1. Validate bounds and BLAKE3 integrity on every supplied inline blob & thumbnail first.
    let mut verified_blobs: HashMap<ContentHash, &[u8]> =
        HashMap::with_capacity(inline_blobs.len());
    for blob in inline_blobs {
        if blob.bytes.len() as u64 > INLINE_BLOB_MAX_BYTES {
            return Err(SyncError::Wire(
                "inline blob exceeded INLINE_BLOB_MAX_BYTES".into(),
            ));
        }
        let actual = hash_bytes(&blob.bytes);
        if actual != blob.hash {
            return Err(SyncError::BlobIntegrityMismatch {
                expected: blob.hash.to_hex(),
                actual: actual.to_hex(),
            });
        }
        verified_blobs.insert(blob.hash, &blob.bytes);
    }

    let mut verified_thumbs: HashMap<ContentHash, &[u8]> =
        HashMap::with_capacity(inline_thumbs.len());
    for thumb in inline_thumbs {
        if thumb.bytes.len() as u64 > INLINE_THUMB_MAX_BYTES {
            return Err(SyncError::Wire(
                "inline thumbnail exceeded INLINE_THUMB_MAX_BYTES".into(),
            ));
        }
        let actual = hash_bytes(&thumb.bytes);
        if actual != thumb.hash {
            return Err(SyncError::BlobIntegrityMismatch {
                expected: thumb.hash.to_hex(),
                actual: actual.to_hex(),
            });
        }
        verified_thumbs.insert(thumb.hash, &thumb.bytes);
    }

    // 2. Reconcile all ops in ONE SQLite transaction without echoing duplicate sync_ops.
    let outcome = store.apply_remote_sync_ops_batch(ops, clock)?;

    // 3. Persist ONLY inline blobs/thumbs referenced by actually-applied items (zero orphan disk
    //    growth from ignored or `is_local_only` ops).
    let (wanted_blobs, wanted_thumbs) = collect_referenced_hashes(&outcome.applied_items);
    for hash in wanted_blobs {
        if let Some(bytes) = verified_blobs.get(&hash) {
            store.blobs().put_blob(bytes)?;
        }
    }
    for hash in wanted_thumbs {
        if let Some(bytes) = verified_thumbs.get(&hash) {
            store.blobs().put_thumb_bytes(bytes)?;
        }
    }

    Ok((outcome.applied, outcome.ignored, outcome.max_seq))
}
