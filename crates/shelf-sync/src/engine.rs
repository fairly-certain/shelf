//! Bidirectional sync protocol engine: approved-peer enforcement on every frame, `Hello`-gated
//! version negotiation, single-transaction HLC batch reconciliation, bounded eager content, and
//! non-blocking SQLite I/O. Content that does not fit in a batch moves through [`crate::fetch`].

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iroh::Endpoint;
use iroh::endpoint::{Connection, ConnectionError, RecvStream, SendStream, VarInt};
use serde::{Deserialize, Serialize};
use shelf_core::{Clock, SystemClock};
use shelf_protocol::{
    ClipItem, ContentHash, DeviceId, FetchState, ItemDetails, ItemId, RepresentationMeta, SyncOp,
    SyncOpKind,
};
use shelf_store::{
    ContentPart, MissingPart, ShareState, ShelfStore, StagedFile, StoreError, SyncPeerRecord,
};

use crate::SyncError;
use crate::budget::{Budget, Limits, Take};
use crate::endpoint::{
    ALPN_SHELF_SYNC, APP_ERR_PROTOCOL, APP_ERR_UNAUTHORIZED, APP_ERR_ZERO_RTT_REJECTED,
};
use crate::fetch::{PartEnd, receive_part, serve_fetch};
use crate::ticket::endpoint_addr_from_parts;
use crate::wire::{
    EAGER_MAX_BYTES, EAGER_TEXT_MAX_BYTES, InlineBlob, MAX_BATCH_PAYLOAD_BYTES, MAX_FRAME_BYTES,
    MAX_OPS_PER_BATCH, SyncFrame, WIRE_PROTOCOL_VERSION, read_frame, write_frame,
};

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long either side waits for the other's next frame or bytes.
pub(crate) const RPC_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a clip deleted here holds back its unsent operations while the delete can be undone.
pub(crate) const UNDO_HOLD_MS: u64 = 60_000;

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

/// Handles one incoming authenticated Iroh QUIC connection from a remote peer.
pub async fn handle_incoming_connection(
    conn: Connection,
    ctx: SyncContext,
) -> Result<(), SyncError> {
    let remote_id = conn.remote_id().to_string();
    if let Err(err) = require_authorized(&ctx, &remote_id).await {
        conn.close(APP_ERR_UNAUTHORIZED, b"unauthorized peer");
        return Err(err);
    }

    let mut pushed_bytes = 0;
    while let Ok((mut send, mut recv)) = conn.accept_bi().await {
        if recv.is_0rtt() {
            conn.close(APP_ERR_ZERO_RTT_REJECTED, b"0-rtt rejected");
            return Err(SyncError::Wire("rejected 0-rtt stream".into()));
        }
        // Checked again for every frame, so revoking a peer ends sessions that are already open.
        match handle_bidi_stream(&remote_id, &mut send, &mut recv, &ctx, &mut pushed_bytes).await {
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
    Ok(())
}

async fn handle_bidi_stream(
    remote_id: &str,
    send: &mut SendStream,
    recv: &mut RecvStream,
    ctx: &SyncContext,
    pushed_bytes: &mut u64,
) -> Result<(), SyncError> {
    let mut negotiated_device: Option<DeviceId> = None;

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
                let OutgoingBatch {
                    ops,
                    inline_blobs,
                    inline_thumbs,
                    has_more,
                    next_seq,
                } = ctx
                    .with_store(move |store| {
                        let now = SystemClock.now_unix_ms();
                        collect_outgoing_batch(store, after_seq, exclude.as_deref(), cap, now)
                    })
                    .await?;
                write_frame(
                    send,
                    &SyncFrame::OpsBatch {
                        ops_json: encode_ops_json(&ops)?,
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
                *pushed_bytes += payload_bytes(&ops_json, &inline_blobs, &inline_thumbs);
                if *pushed_bytes > ctx.limits.pass_bytes {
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
            _ => return Err(SyncError::Wire("unexpected request frame".into())),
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
    // 1. Handshake
    let mut session = Session::open(endpoint, peer, &ctx.device_id).await?;
    let result = exchange_ops(&mut session, peer, ctx).await;
    if result.is_ok() {
        drop(session.send.finish());
    }
    result.map_err(|err| session.explain(err))
}

async fn exchange_ops(
    session: &mut Session,
    peer: &SyncPeerRecord,
    ctx: &SyncContext,
) -> Result<PeerSyncReport, SyncError> {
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

    // 2. Pull missed remote ops since `last_pulled_seq`
    let distinct_device_ids = remote_device_id != ctx.device_id;
    let mut pulled_cursor = peer.last_pulled_seq;
    let mut budget = Budget::new(ctx.limits);
    let in_parts = || {
        let mib = ctx.limits.pass_bytes / (1024 * 1024);
        let name = &peer.name;
        Some(format!(
            "{name} has more than {mib} MiB waiting, so it is coming in parts"
        ))
    };
    'pull: loop {
        write_frame(
            &mut session.send,
            &SyncFrame::PullOps {
                after_seq: pulled_cursor,
                max_ops: MAX_OPS_PER_BATCH,
                exclude_device: distinct_device_ids.then(|| ctx.device_id.clone()),
            },
        )
        .await?;
        let (ops_json, inline_blobs, inline_thumbs, has_more, next_seq) =
            match expect_frame(&mut session.recv).await? {
                SyncFrame::OpsBatch {
                    ops_json,
                    inline_blobs,
                    inline_thumbs,
                    has_more,
                    next_seq,
                } => (ops_json, inline_blobs, inline_thumbs, has_more, next_seq),
                SyncFrame::Error { message } => return Err(SyncError::Wire(message)),
                _ => return Err(SyncError::Wire("expected OpsBatch".into())),
            };

        report.inline_blobs_received += u32::try_from(inline_blobs.len()).unwrap_or(0);
        report.inline_thumbs_received += u32::try_from(inline_thumbs.len()).unwrap_or(0);

        if ops_json.len() > MAX_OPS_PER_BATCH as usize {
            return Err(SyncError::Wire(
                "peer OpsBatch exceeded MAX_OPS_PER_BATCH".into(),
            ));
        }

        if next_seq < pulled_cursor || (has_more && next_seq == pulled_cursor) {
            return Err(SyncError::Wire("peer returned a stuck OpsBatch".into()));
        }

        budget.start_batch(payload_bytes(&ops_json, &inline_blobs, &inline_thumbs));
        let ops = decode_ops_json(&ops_json)?;
        let batch = ctx
            .with_store(move |store| {
                apply_received_batch(store, &ops, &inline_blobs, &inline_thumbs, &SystemClock)
            })
            .await?;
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
                PartEnd::Lost(err) => return Err(err),
                PartEnd::NotSaved(err) => return Err(err.into()),
                // The other transfer may still fail, so do not move past this batch yet.
                PartEnd::Busy => {
                    return Err(SyncError::Wire("content is already on its way".into()));
                }
                PartEnd::Stored | PartEnd::DeletedHere | PartEnd::No(_) | PartEnd::Failed(_) => {}
            }
        }
        if next_seq > pulled_cursor {
            pulled_cursor = next_seq;
            let peer_id = peer.endpoint_id.clone();
            ctx.with_store(move |store| {
                let now = SystemClock.now_unix_ms();
                Ok(store.update_peer_cursors(&peer_id, Some(next_seq), None, now)?)
            })
            .await?;
        }

        if !has_more {
            break;
        }
        if budget.is_spent() {
            report.note = in_parts();
            break;
        }
    }

    // 3. Push new local ops since `last_pushed_seq`
    let mut pushed_cursor = peer.last_pushed_seq;
    let mut pushed_bytes = 0;
    loop {
        let exclude = distinct_device_ids.then(|| remote_device_id.as_str().to_owned());
        let cursor_snap = pushed_cursor;
        let OutgoingBatch {
            ops,
            inline_blobs,
            inline_thumbs,
            has_more,
            next_seq,
        } = ctx
            .with_store(move |store| {
                collect_outgoing_batch(
                    store,
                    cursor_snap,
                    exclude.as_deref(),
                    MAX_OPS_PER_BATCH as usize,
                    SystemClock.now_unix_ms(),
                )
            })
            .await?;
        if !ops.is_empty() {
            let ops_json = encode_ops_json(&ops)?;
            pushed_bytes += payload_bytes(&ops_json, &inline_blobs, &inline_thumbs);
            // The other side would refuse it. The next pass goes on from here.
            if pushed_bytes > ctx.limits.pass_bytes {
                break;
            }
            report.pushed_ops += u32::try_from(ops.len()).unwrap_or(0);
            write_frame(
                &mut session.send,
                &SyncFrame::PushOps {
                    ops_json,
                    inline_blobs,
                    inline_thumbs,
                },
            )
            .await?;
            match expect_frame(&mut session.recv).await? {
                SyncFrame::PushAck { .. } => {}
                SyncFrame::Error { message } => return Err(SyncError::Wire(message)),
                _ => return Err(SyncError::Wire("expected PushAck".into())),
            }
        }
        if next_seq > pushed_cursor {
            pushed_cursor = next_seq;
            let peer_id = peer.endpoint_id.clone();
            ctx.with_store(move |store| {
                let now = SystemClock.now_unix_ms();
                Ok(store.update_peer_cursors(&peer_id, None, Some(next_seq), now)?)
            })
            .await?;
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

    Ok(report)
}

/// An open, version-checked stream to one peer. Dropping it closes the connection at once, which is
/// what stops the other side sending when a fetch is cancelled.
pub(crate) struct Session {
    conn: Connection,
    pub(crate) send: SendStream,
    pub(crate) recv: RecvStream,
    pub(crate) device_id: DeviceId,
    peer_name: String,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.conn.close(VarInt::from_u32(0), b"done");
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

    fn closed_with(&self) -> Option<VarInt> {
        close_code(&self.conn)
    }

    /// Replaces a broken-stream error with the reason the peer gave for closing, if it gave one.
    pub(crate) fn explain(&self, err: SyncError) -> SyncError {
        explain_close(&self.conn, &self.peer_name).unwrap_or(err)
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
    pub(crate) ops: Vec<(i64, SyncOp)>,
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

/// Whether a representation crosses by itself rather than waiting to be asked for.
fn crosses_by_itself(rep: &RepresentationMeta) -> bool {
    let is_text = rep.mime.starts_with("text/")
        || matches!(rep.mime.as_str(), "application/json" | "application/xml");
    rep.byte_size <= EAGER_MAX_BYTES || (is_text && rep.byte_size <= EAGER_TEXT_MAX_BYTES)
}

fn thumb_hashes(item: &ClipItem) -> impl Iterator<Item = ContentHash> {
    let thumb = match &item.details {
        ItemDetails::Image(meta) => meta.thumb_hash,
        ItemDetails::File(meta) => meta.thumb_hash,
        _ => None,
    };
    let icon = item.source_app.as_ref().and_then(|app| app.icon_hash);
    [thumb, icon].into_iter().flatten()
}

pub(crate) fn collect_outgoing_batch(
    store: &ShelfStore,
    after_seq: i64,
    exclude_device: Option<&str>,
    limit: usize,
    now_ms: u64,
) -> Result<OutgoingBatch, SyncError> {
    let candidates = store.sync_ops_for_peer_since(after_seq, exclude_device, limit + 1)?;
    let mut batch = OutgoingBatch {
        ops: Vec::with_capacity(candidates.len().min(limit)),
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
            match store.share_state(op.item_id)? {
                ShareState::Active => {}
                ShareState::Hidden { since_ms }
                    if now_ms.saturating_sub(since_ms) < UNDO_HOLD_MS =>
                {
                    batch.has_more = false;
                    break;
                }
                ShareState::Hidden { .. } | ShareState::Never => {
                    batch.next_seq = seq;
                    continue;
                }
            }
        }

        let op_len = serde_json::to_vec(&op).map_or(512, |v| v.len()) + 16;
        if !batch.ops.is_empty() && used + op_len > MAX_BATCH_PAYLOAD_BYTES {
            batch.has_more = true;
            break;
        }
        let mut budget = MAX_BATCH_PAYLOAD_BYTES.saturating_sub(used + op_len);
        let mut fits = true;
        let mut blobs = Vec::new();
        let mut thumbs = Vec::new();
        if let SyncOpKind::InsertItem { item } = &op.kind {
            for hash in thumb_hashes(item).filter(|hash| !seen_thumbs.contains(hash)) {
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
                            store.blobs().get_blob_prefix(rep.blob_hash, size)?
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
        if !fits && !batch.ops.is_empty() {
            batch.has_more = true;
            break;
        }

        used = MAX_BATCH_PAYLOAD_BYTES - budget;
        seen_blobs.extend(blobs.iter().map(|b| b.hash));
        seen_thumbs.extend(thumbs.iter().map(|t| t.hash));
        batch.inline_blobs.append(&mut blobs);
        batch.inline_thumbs.append(&mut thumbs);
        batch.next_seq = seq;
        batch.ops.push((seq, op));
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

/// Checks inline content against the digests it was sent under, and readies it for the store.
fn stage_inline(
    supplied: &[InlineBlob],
    stage: impl Fn(&[u8]) -> Result<StagedFile, StoreError>,
) -> Result<Vec<StagedFile>, SyncError> {
    supplied
        .iter()
        .map(|blob| {
            if blob.bytes.len() as u64 > EAGER_MAX_BYTES {
                return Err(SyncError::Wire("inline content is too large".into()));
            }
            let staged = stage(&blob.bytes)?;
            if staged.hash() == blob.hash {
                Ok(staged)
            } else {
                Err(SyncError::Integrity {
                    expected: blob.hash.to_hex(),
                })
            }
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
    let mut arrived = stage_inline(inline_blobs, |raw| store.blobs().stage_blob(raw))?;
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
