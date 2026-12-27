//! Metadata-only Server-Sent Events (`GET /events`) stream with replay cursors, purge reset
//! frames, bounded slow-consumer timeouts, heartbeats, and live token revocation checks.

use std::collections::HashMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use http::header::{CACHE_CONTROL, CONNECTION, CONTENT_TYPE, HeaderName, HeaderValue};
use http::{Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame};
use serde_json::json;
use shelf_core::AgentPolicy;
use shelf_store::{
    DurableEvent, EVENT_KIND_BEFORE_IMAGE, EVENT_KIND_ERASED, EVENT_KIND_HANDOFF,
    EVENT_KIND_PASTED, EVENT_KIND_SEARCH_MISS, InboxCapability, InboxTokenRecord, ShelfStore,
};
use tokio::sync::{OwnedSemaphorePermit, mpsc, watch};
use tokio::time::timeout;

use super::auth::{
    apply_security_headers, bad_request, internal_error, json_response, recent_or_saved_cutoff,
};
use super::projection::phone_read_policy;
use super::{InboxBody, InboxState};

/// SQLite `events_after` fallback poll interval for headless SSE streams (`500 ms`).
const SSE_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// SSE heartbeat comment and token-revocation re-check interval (`25 s`).
const SSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);
/// Maximum events fetched per SSE poll batch.
const SSE_BATCH_LIMIT: usize = 64;
/// Bounded per-SSE outbound frame queue capacity.
const SSE_CHANNEL_CAPACITY: usize = 64;
/// Bounded timeout for delivering a single frame to an SSE client channel.
pub(super) const SSE_SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Zero-dependency streaming HTTP body backed by a bounded `tokio::sync::mpsc::Receiver<Bytes>`.
struct SseBody(mpsc::Receiver<Bytes>);

impl Body for SseBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.0
            .poll_recv(cx)
            .map(|opt| opt.map(|chunk| Ok(Frame::data(chunk))))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "SSE handler takes connection permit, shutdown watch, and header state explicitly"
)]
pub(super) async fn handle_events(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    raw_bearer: String,
    last_event_id_hdr: Option<String>,
    params: HashMap<String, String>,
    is_sse: Arc<AtomicBool>,
    conn_permit: Arc<Mutex<Option<OwnedSemaphorePermit>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Response<InboxBody> {
    let raw_cursor = last_event_id_hdr
        .as_deref()
        .or_else(|| params.get("after_seq").map(String::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let parsed_cursor: Option<i64> = match raw_cursor {
        Some(s) => match s.parse::<i64>() {
            Ok(n) if n >= 0 => Some(n),
            _ => return bad_request("Last-Event-ID / after_seq must be a non-negative integer"),
        },
        None => None,
    };

    let Ok(sse_permit) = Arc::clone(&state.sse_permits).try_acquire_owned() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({
                "error": "sse_limit_reached",
                "message": "too many concurrent event streams"
            }),
            &[],
        );
    };

    let init_state = Arc::clone(&state);
    let initial_seq_res = tokio::task::spawn_blocking(move || {
        let store = init_state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let latest = store.latest_event_seq()?;
        let purged = store.purged_before_seq()?;
        let (cursor, reset_to) = match parsed_cursor {
            Some(c) if c > 0 && purged > 0 && c < purged => (latest, Some(latest)),
            Some(c) => (c, None),
            None => (latest, None),
        };
        Ok::<(i64, Option<i64>), shelf_store::StoreError>((cursor, reset_to))
    })
    .await;

    let (mut cursor_seq, initial_reset_seq) = match initial_seq_res {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => return internal_error("events_init", &err),
        Err(err) => return internal_error("events_init_join", &err),
    };

    // Promote this connection from the regular 32-slot pool into the dedicated 8-slot SSE pool.
    is_sse.store(true, Ordering::Release);
    drop(
        conn_permit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take(),
    );

    let (tx, rx) = mpsc::channel::<Bytes>(SSE_CHANNEL_CAPACITY);
    let mut wake_rx = state.event_wake_tx.subscribe();
    let stream_state = Arc::clone(&state);

    tokio::spawn(async move {
        let _sse_permit = sse_permit;
        if !sse_send_bounded(
            &tx,
            &mut shutdown_rx,
            Bytes::from_static(b": connected\n\n"),
        )
        .await
        {
            return;
        }
        if let Some(current_seq) = initial_reset_seq
            && !sse_send_bounded(&tx, &mut shutdown_rx, format_sse_reset_frame(current_seq)).await
        {
            return;
        }
        let mut poll_tick = tokio::time::interval(SSE_POLL_INTERVAL);
        poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut heartbeat_tick = tokio::time::interval(SSE_HEARTBEAT_INTERVAL);
        heartbeat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        heartbeat_tick.tick().await;

        loop {
            let poll_state = Arc::clone(&stream_state);
            let bearer_check = raw_bearer.clone();
            let batch_res = tokio::task::spawn_blocking(move || {
                let store = poll_state
                    .store
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(fresh_tok) = store.verify_inbox_token(&bearer_check)? else {
                    return Ok::<Option<(Option<i64>, Vec<(i64, Bytes)>)>, shelf_store::StoreError>(
                        None,
                    );
                };
                if !fresh_tok.has_capability(InboxCapability::EventsSubscribe) {
                    return Ok(None);
                }
                let purged = store.purged_before_seq()?;
                if cursor_seq > 0 && purged > 0 && cursor_seq < purged {
                    let latest = store.latest_event_seq()?;
                    return Ok(Some((Some(latest), Vec::new())));
                }
                let events = store.events_after(cursor_seq, SSE_BATCH_LIMIT)?;
                if events.is_empty() {
                    return Ok(Some((None, Vec::new())));
                }
                let policy = phone_read_policy(&store)?;
                let cutoff = recent_or_saved_cutoff(&fresh_tok, poll_state.clock.now_unix_ms());
                let mut frames = Vec::with_capacity(events.len());
                for ev in events {
                    let seq = ev.seq;
                    if event_visible_to_token(&store, &fresh_tok, &ev, &policy, cutoff)? {
                        frames.push((seq, format_sse_frame(&ev)));
                    } else {
                        // Still advance cursor so filtered events are not re-read on every poll.
                        frames.push((seq, Bytes::new()));
                    }
                }
                Ok(Some((None, frames)))
            })
            .await;

            match batch_res {
                Ok(Ok(Some((Some(reset_seq), _)))) => {
                    cursor_seq = reset_seq;
                    if !sse_send_bounded(&tx, &mut shutdown_rx, format_sse_reset_frame(reset_seq))
                        .await
                    {
                        return;
                    }
                }
                Ok(Ok(Some((None, frames)))) => {
                    for (seq, chunk) in frames {
                        if seq > cursor_seq {
                            cursor_seq = seq;
                        }
                        if !chunk.is_empty()
                            && !sse_send_bounded(&tx, &mut shutdown_rx, chunk).await
                        {
                            return;
                        }
                    }
                }
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => {
                    // Token revoked, lost capability, or store failed: terminate stream immediately.
                    return;
                }
            }

            tokio::select! {
                _ = tx.closed() => return,
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return;
                    }
                }
                _ = wake_rx.recv() => {}
                _ = poll_tick.tick() => {}
                _ = heartbeat_tick.tick() => {
                    let hb_state = Arc::clone(&stream_state);
                    let hb_bearer = raw_bearer.clone();
                    let still_valid = tokio::task::spawn_blocking(move || {
                        let store = hb_state
                            .store
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        matches!(
                            store.verify_inbox_token(&hb_bearer),
                            Ok(Some(tok)) if tok.has_capability(InboxCapability::EventsSubscribe)
                        )
                    })
                    .await
                    .unwrap_or(false);
                    if !still_valid {
                        return;
                    }
                    if !sse_send_bounded(
                        &tx,
                        &mut shutdown_rx,
                        Bytes::from_static(b": heartbeat\n\n"),
                    )
                    .await
                    {
                        return;
                    }
                }
            }
        }
    });

    // Ensure unused `token` binding is documented as checked before promoting stream.
    let _ = &token.id;

    let mut resp = Response::new(SseBody(rx).boxed());
    *resp.status_mut() = StatusCode::OK;
    apply_security_headers(resp.headers_mut(), false);
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    // Always close the underlying HTTP/1.1 connection when the SSE stream ends (e.g. token
    // revocation or shutdown) so clients immediately observe TCP EOF.
    resp.headers_mut()
        .insert(CONNECTION, HeaderValue::from_static("close"));
    resp
}

pub(super) async fn sse_send_bounded(
    tx: &mpsc::Sender<Bytes>,
    shutdown_rx: &mut watch::Receiver<bool>,
    frame: Bytes,
) -> bool {
    sse_send_bounded_with_timeout(tx, shutdown_rx, frame, SSE_SEND_TIMEOUT).await
}

pub(super) async fn sse_send_bounded_with_timeout(
    tx: &mpsc::Sender<Bytes>,
    shutdown_rx: &mut watch::Receiver<bool>,
    frame: Bytes,
    send_timeout: Duration,
) -> bool {
    tokio::select! {
        _changed = shutdown_rx.changed() => {
            false
        }
        res = timeout(send_timeout, tx.send(frame)) => {
            matches!(res, Ok(Ok(())))
        }
    }
}

pub(super) fn format_sse_reset_frame(current_seq: i64) -> Bytes {
    let payload = json!({
        "reason": "lagged",
        "current_seq": current_seq,
    });
    Bytes::from(format!("event: reset\ndata: {payload}\n\n"))
}

fn event_visible_to_token(
    store: &ShelfStore,
    token: &InboxTokenRecord,
    ev: &DurableEvent,
    policy: &AgentPolicy,
    cutoff: Option<u64>,
) -> Result<bool, shelf_store::StoreError> {
    // Phones never see internal rows, local search misses, or desktop paste destinations.
    if ev.kind == EVENT_KIND_BEFORE_IMAGE
        || ev.kind == EVENT_KIND_SEARCH_MISS
        || ev.kind == EVENT_KIND_PASTED
    {
        return Ok(false);
    }
    if ev.kind == EVENT_KIND_HANDOFF {
        if !token.has_capability(InboxCapability::HandoffOffer) {
            return Ok(false);
        }
        let matches_device = ev.source.as_deref() == Some(token.name.as_str())
            || ev.actor_name.as_deref() == Some(token.name.as_str());
        if !matches_device {
            return Ok(false);
        }
    }
    let Some(item_id) = ev.item_id else {
        // Item-less triggers still respect the token's age cutoff.
        return Ok(cutoff.is_none_or(|c| ev.at_ms >= c));
    };
    let Some(item) = store.get_item(item_id)? else {
        // An erased item may have already been purged; enforce age cutoff on purged IDs too.
        return Ok(ev.kind == EVENT_KIND_ERASED && cutoff.is_none_or(|c| ev.at_ms >= c));
    };
    if item.deleted_at_ms.is_some() && ev.kind != EVENT_KIND_ERASED {
        return Ok(false);
    }
    let bundle = item.source_app.as_ref().map(|a| a.bundle_id.as_str());
    if !policy.can_read_item(item.is_local_only, bundle) {
        return Ok(false);
    }
    if ev.kind != EVENT_KIND_ERASED
        && let Some(c) = cutoff
        && item.updated_at_ms < c
        && !item.is_saved
    {
        return Ok(false);
    }
    Ok(true)
}

pub(super) fn format_sse_frame(ev: &DurableEvent) -> Bytes {
    // Strictly metadata-only: never includes clip body text or raw `detail`.
    let event_name: String = ev
        .kind
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let event_name = if event_name.is_empty() {
        "event"
    } else {
        event_name.as_str()
    };
    let payload = json!({
        "seq": ev.seq,
        "event_id": ev.event_id,
        "at_ms": ev.at_ms,
        "item_id": ev.item_id.map(|id| id.to_string()),
        "kind": ev.kind,
        "source": ev.source,
        "actor_name": ev.actor_name,
        "device_id": ev.device_id,
    });
    let frame = format!("id: {}\nevent: {event_name}\ndata: {payload}\n\n", ev.seq);
    Bytes::from(frame)
}
