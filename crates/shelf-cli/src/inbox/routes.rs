//! HTTP route handlers for `shelf inbox`: `/now`, `/search`, `/item/:id*`, `/clip`,
//! `/trigger`, and `/handoff`.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use http::header::{CONTENT_DISPOSITION, CONTENT_TYPE, HeaderName, HeaderValue};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::body::{Bytes, Incoming};
use serde::Deserialize;
use serde_json::{Value, json};
use shelf_core::{AgentPolicy, ParsedQuery, PrivacyPolicy, hash_bytes};
use shelf_platform::FakePlatform;
use shelf_protocol::formats::SOURCE_URL_UTI;
use shelf_protocol::{
    ActorAttestation, ActorKind, ActorMeta, ClipEvent, ClipEventKind, ContentKind, HANDFUL_UTI,
    HandfulManifest, ItemId,
};
use shelf_store::{
    AtomicInboxIngestOutcome, AtomicInboxTriggerOutcome, BatchEntryOutcome, BatchHandfulSpec,
    BatchIngestEntry, BatchIngestOutcome, DEFAULT_MEANING_MIN_SCORE, InboxCapability,
    InboxIdempotencyLookup, InboxIdempotencyRecord, InboxIdempotencySpec, InboxTokenRecord,
    IngestMeta, IngestOptions, IngestSourceApp, RawRepresentation, SearchCursor, ShelfStore,
    VectorIndex, ingest_batch_with_idempotency, ingest_clipboard_items_with_idempotency,
    validate_trigger_request_id,
};
use tokio::time::timeout;

use crate::ipc::ShelfNotifyEvent;
use crate::meaning::{
    MeaningStatus, fetch_query_embedding, free_text_query, rank_meaning_hits_with_policy,
    resolve_sense_socket, should_auto_spawn_sense,
};
use crate::ops::{MAX_HANDFUL_MANIFEST_BYTES, ShelfOps};

use super::auth::{
    apply_security_headers, bad_request, can_read_items, empty_no_content, internal_error,
    json_response, not_found_json, recent_or_saved_cutoff, tighten_cutoff, unauthorized,
};
use super::multipart::{
    ClipSubmission, ParsedClip, hex_encode, parse_clip_submission, slugify_device,
};
use super::projection::{
    HandfulMemberView, InboxItemView, build_item_views, expand_handful_members, item_thumb_hash,
    item_visible_under_policy, load_phone_visible_item, phone_read_policy, presence_label,
    preview_from_summary, primary_representation, read_item_plain_text,
    render_filtered_handful_summary, safe_download_mime, short_id,
};
use super::{
    ALLOWED_TRIGGER_ACTIONS, BODY_READ_TIMEOUT, DEFAULT_SEARCH_LIMIT, ITEM_INLINE_TEXT_BYTES,
    InboxBody, InboxState, MAX_CONTROL_BODY_BYTES, MAX_JSON_BODY_BYTES, MAX_MEDIA_BODY_BYTES,
    MAX_MULTIPART_BODY_BYTES, MAX_SEARCH_LIMIT, MAX_TEXT_BODY_BYTES, MAX_TRIGGER_DETAIL_CHARS,
    NOW_INLINE_TEXT_BYTES, full_body, notify_listener_async, notify_listeners_async,
};

pub(super) async fn handle_now(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    want_text: bool,
) -> (Response<InboxBody>, Option<ItemId>) {
    let token_for_work = token.clone();
    let res = tokio::task::spawn_blocking(move || {
        let store = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let policy = phone_read_policy(&store)?;
        let cutoff = recent_or_saved_cutoff(&token_for_work, state.clock.now_unix_ms());
        let query = ParsedQuery {
            recent_or_saved_after_ms: cutoff,
            ..Default::default()
        };
        let page = store.search_for_agent_after(&query, &policy, 1, None)?;
        let Some(item) = page.items.into_iter().next() else {
            return Ok::<NowOutcome, shelf_store::StoreError>(NowOutcome::Empty);
        };
        if want_text {
            let presence = presence_label(store.item_presence(&item));
            let text = read_item_plain_text(&store, &item, ITEM_INLINE_TEXT_BYTES)?;
            return Ok(match text {
                Some((s, truncated)) => NowOutcome::PlainText {
                    text: s,
                    truncated,
                    id: item.id,
                    kind: item.kind,
                },
                None => NowOutcome::NoPlainText {
                    id: item.id,
                    kind: item.kind,
                    presence,
                },
            });
        }
        let views = build_item_views(
            &store,
            &state.device_id,
            std::slice::from_ref(&item),
            Some(NOW_INLINE_TEXT_BYTES),
            true,
        )?;
        let Some(view) = views.into_iter().next() else {
            return Ok(NowOutcome::Empty);
        };
        Ok(NowOutcome::Json {
            id: item.id,
            view: Box::new(view),
        })
    })
    .await;

    match res {
        Ok(Ok(NowOutcome::Empty)) if want_text => (empty_no_content(None, None), None),
        Ok(Ok(NowOutcome::NoPlainText { id, kind, presence })) => {
            (empty_no_content(Some(kind), Some(presence)), Some(id))
        }
        Ok(Ok(NowOutcome::PlainText {
            text,
            truncated,
            id,
            kind,
        })) => {
            let mut resp = Response::new(full_body(text));
            *resp.status_mut() = StatusCode::OK;
            apply_security_headers(resp.headers_mut(), false);
            resp.headers_mut().insert(
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            if let Ok(val) = HeaderValue::from_str(&id.to_string()) {
                resp.headers_mut()
                    .insert(HeaderName::from_static("x-shelf-item-id"), val);
            }
            resp.headers_mut().insert(
                HeaderName::from_static("x-shelf-kind"),
                HeaderValue::from_static(kind.as_str()),
            );
            if truncated {
                resp.headers_mut().insert(
                    HeaderName::from_static("x-shelf-truncated"),
                    HeaderValue::from_static("true"),
                );
            }
            (resp, Some(id))
        }
        Ok(Ok(NowOutcome::Empty)) => (
            json_response(
                StatusCode::OK,
                &json!({
                    "device": token.name,
                    "scope": token.scope,
                    "capabilities": token.effective_capabilities(),
                    "item": Value::Null,
                }),
                &[],
            ),
            None,
        ),
        Ok(Ok(NowOutcome::Json { id, view })) => (
            json_response(
                StatusCode::OK,
                &json!({
                    "device": token.name,
                    "scope": token.scope,
                    "capabilities": token.effective_capabilities(),
                    "item": view,
                }),
                &[],
            ),
            Some(id),
        ),
        Ok(Err(err)) => (internal_error("now", &err), None),
        Err(err) => (internal_error("now_join", &err), None),
    }
}

enum NowOutcome {
    Empty,
    NoPlainText {
        id: ItemId,
        kind: ContentKind,
        presence: &'static str,
    },
    PlainText {
        text: String,
        truncated: bool,
        id: ItemId,
        kind: ContentKind,
    },
    Json {
        id: ItemId,
        view: Box<InboxItemView>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchMode {
    Exact,
    Meaning,
    Hybrid,
}

impl SearchMode {
    fn parse(raw: Option<&str>) -> Result<Self, &'static str> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("exact") => Ok(Self::Exact),
            Some("meaning") => Ok(Self::Meaning),
            Some("hybrid") => Ok(Self::Hybrid),
            Some(_) => Err("invalid mode; expected exact, meaning, or hybrid"),
        }
    }
}

pub(super) async fn handle_search(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    params: HashMap<String, String>,
) -> Response<InboxBody> {
    let query_text = params.get("q").cloned().unwrap_or_default();
    let mode = match SearchMode::parse(params.get("mode").map(String::as_str)) {
        Ok(m) => m,
        Err(msg) => return bad_request(msg),
    };
    let kind = match params
        .get("kind")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match ContentKind::from_str(&raw.to_ascii_lowercase()) {
            Ok(k) => Some(k),
            Err(_) => {
                return bad_request(
                    "invalid kind; expected text, code, link, image, file, or colour",
                );
            }
        },
        None => None,
    };
    let limit = match params.get("limit") {
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if (1..=MAX_SEARCH_LIMIT).contains(&n) => n,
            _ => {
                return bad_request(&format!(
                    "limit must be an integer between 1 and {MAX_SEARCH_LIMIT}"
                ));
            }
        },
        None => DEFAULT_SEARCH_LIMIT,
    };
    let cursor = match params.get("cursor").filter(|s| !s.is_empty()) {
        Some(raw) => match SearchCursor::decode(raw) {
            Some(c) => Some(c),
            None => return bad_request("invalid pagination cursor"),
        },
        None => None,
    };

    // Phase 1: lock store briefly for exact search + VectorIndex cache lookup, then drop lock.
    let phase1_state = Arc::clone(&state);
    let phase1_token = token.clone();
    let phase1 = tokio::task::spawn_blocking(move || {
        let store = phase1_state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let policy = phone_read_policy(&store)?;
        let now_ms = phase1_state.clock.now_unix_ms();
        let cutoff = recent_or_saved_cutoff(&phase1_token, now_ms);
        let mut parsed = store.parse_query(&query_text, phase1_state.clock.as_ref())?;
        if let Some(k) = kind {
            parsed.kind = Some(k);
        }
        parsed.recent_or_saved_after_ms = tighten_cutoff(parsed.recent_or_saved_after_ms, cutoff);

        let mut items: Vec<InboxItemView> = Vec::new();
        let mut exact_ids: HashSet<ItemId> = HashSet::new();
        let mut next_cursor: Option<String> = None;

        if mode != SearchMode::Meaning {
            let page = store.search_for_agent_after(&parsed, &policy, limit, cursor)?;
            exact_ids.extend(page.items.iter().map(|it| it.id));
            items = build_item_views(&store, &phase1_state.device_id, &page.items, None, false)?;
            for view in &mut items {
                view.match_source = Some("exact");
            }
            next_cursor = page.next.map(|c| c.encode());
        }

        let embed_text = free_text_query(&parsed);
        let meaning_limit = if mode == SearchMode::Hybrid {
            limit.saturating_sub(items.len())
        } else {
            limit
        };
        let want_meaning = matches!(mode, SearchMode::Meaning | SearchMode::Hybrid)
            && cursor.is_none()
            && !embed_text.is_empty()
            && meaning_limit > 0;

        let mut meaning_status: Option<MeaningStatus> = None;
        let mut meaning_note: Option<String> = None;
        let mut index: Option<Arc<VectorIndex>> = None;

        if want_meaning {
            match phase1_state.get_or_load_vector_index(&store)? {
                None => {
                    meaning_status = Some(MeaningStatus::NoVectorsIndexed);
                    meaning_note =
                        Some("No vectors indexed yet; run 'shelf-sense embed' first.".to_owned());
                }
                Some(loaded) => {
                    index = Some(loaded);
                }
            }
        }

        Ok::<SearchPhase1, shelf_store::StoreError>(SearchPhase1 {
            items,
            exact_ids,
            next_cursor,
            parsed,
            policy,
            embed_text,
            meaning_limit,
            index,
            meaning_status,
            meaning_note,
        })
    })
    .await;

    let mut data = match phase1 {
        Ok(Ok(p)) => p,
        Ok(Err(err)) => return internal_error("search", &err),
        Err(err) => return internal_error("search_join", &err),
    };

    // Phase 2: fetch query embedding from `sense.sock` WITHOUT holding `state.store.lock()`.
    if let Some(index) = data.index.take() {
        let (sock_path, allow_spawn) = match state.sense_socket.as_deref() {
            Some(sock) => (sock.to_path_buf(), false),
            None => {
                let (sock, is_override) = resolve_sense_socket(&state.data_dir);
                (sock, should_auto_spawn_sense(is_override))
            }
        };
        let data_dir = state.data_dir.clone();
        let embed_text = data.embed_text.clone();
        let emb_res = tokio::task::spawn_blocking(move || {
            fetch_query_embedding(&sock_path, &data_dir, &embed_text, allow_spawn)
        })
        .await;

        match emb_res {
            Ok(Ok(embedded)) => {
                // Phase 3: re-acquire store lock briefly for pure CPU scoring + SQLite hydration.
                let phase3_state = Arc::clone(&state);
                let parsed = data.parsed;
                let policy = data.policy;
                let exact_ids = data.exact_ids;
                let meaning_limit = data.meaning_limit;
                let tok_name = token.name;
                let rank_res = tokio::task::spawn_blocking(move || {
                    let mut store = phase3_state
                        .store
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let fake = FakePlatform::new();
                    let ops = ShelfOps {
                        store: &mut store,
                        clipboard: &fake,
                        injector: &fake,
                        clock: phase3_state.clock.as_ref(),
                        data_dir: phase3_state.data_dir.clone(),
                        device_id: phase3_state.device_id.clone(),
                        agent_name: tok_name,
                        explicit_agent: false,
                    };
                    let outcome = rank_meaning_hits_with_policy(
                        &ops,
                        &parsed,
                        &policy,
                        meaning_limit,
                        DEFAULT_MEANING_MIN_SCORE,
                        &exact_ids,
                        index.as_ref(),
                        &embedded,
                    );
                    let (status, note, views) = match outcome {
                        Ok(out) => {
                            let mut hit_items = Vec::with_capacity(out.items.len());
                            let mut hit_scores = Vec::with_capacity(out.items.len());
                            for hit in out.items {
                                if let Ok(id) = ItemId::from_str(&hit.item.id)
                                    && let Some(item) = store.get_item(id)?
                                    && item.deleted_at_ms.is_none()
                                {
                                    hit_items.push(item);
                                    hit_scores.push(hit.score);
                                }
                            }
                            let mut views = build_item_views(
                                &store,
                                &phase3_state.device_id,
                                &hit_items,
                                None,
                                false,
                            )?;
                            for (view, score) in views.iter_mut().zip(hit_scores) {
                                view.match_source = Some("meaning");
                                view.score = Some(score);
                            }
                            (Some(out.status), out.note, views)
                        }
                        Err(err) => (
                            Some(MeaningStatus::SenseUnavailable),
                            Some(err.message),
                            Vec::new(),
                        ),
                    };
                    Ok::<_, shelf_store::StoreError>((status, note, views))
                })
                .await;

                match rank_res {
                    Ok(Ok((status, note, views))) => {
                        data.meaning_status = status;
                        data.meaning_note = note;
                        data.items.extend(views);
                    }
                    Ok(Err(err)) => return internal_error("search_rank", &err),
                    Err(err) => return internal_error("search_rank_join", &err),
                }
            }
            Ok(Err(degraded)) => {
                data.meaning_status = Some(degraded.status);
                data.meaning_note = degraded.note;
            }
            Err(err) => return internal_error("search_embed_join", &err),
        }
    }

    let mut payload = json!({
        "count": data.items.len(),
        "items": data.items,
        "has_more": data.next_cursor.is_some(),
        "next_cursor": data.next_cursor,
    });
    if let Some(status) = data.meaning_status {
        payload["meaning_status"] = json!(status);
    }
    if let Some(note) = data.meaning_note {
        payload["meaning_note"] = json!(note);
    }
    json_response(StatusCode::OK, &payload, &[])
}

struct SearchPhase1 {
    items: Vec<InboxItemView>,
    exact_ids: HashSet<ItemId>,
    next_cursor: Option<String>,
    parsed: ParsedQuery,
    policy: AgentPolicy,
    embed_text: String,
    meaning_limit: usize,
    index: Option<Arc<VectorIndex>>,
    meaning_status: Option<MeaningStatus>,
    meaning_note: Option<String>,
}

pub(super) async fn handle_item_detail(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    id_str: String,
) -> Response<InboxBody> {
    let Ok(item_id) = ItemId::from_str(&id_str) else {
        return bad_request("invalid clip UUID");
    };
    let res = tokio::task::spawn_blocking(move || {
        let store = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let policy = phone_read_policy(&store)?;
        let cutoff = recent_or_saved_cutoff(&token, state.clock.now_unix_ms());
        let Some(item) = item_visible_under_policy(&store, &policy, item_id, cutoff)? else {
            return Ok::<Option<InboxItemView>, shelf_store::StoreError>(None);
        };
        let mut views = build_item_views(
            &store,
            &state.device_id,
            std::slice::from_ref(&item),
            Some(ITEM_INLINE_TEXT_BYTES),
            true,
        )?;
        let Some(mut view) = views.pop() else {
            return Ok(None);
        };
        if let Some(members) =
            expand_handful_members(&store, &state.device_id, &item, &policy, cutoff)?
        {
            let summary = render_filtered_handful_summary(view.title.as_deref(), &members);
            view.preview_text = preview_from_summary(&summary);
            view.text = Some(summary);
            view.truncated = false;
            view.handful_members = Some(members);
        }
        Ok(Some(view))
    })
    .await;

    match res {
        Ok(Ok(Some(view))) => json_response(StatusCode::OK, &json!(view), &[]),
        Ok(Ok(None)) => not_found_json("clip not found"),
        Ok(Err(err)) => internal_error("item_detail", &err),
        Err(err) => internal_error("item_detail_join", &err),
    }
}

pub(super) async fn handle_item_thumb(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    id_str: String,
) -> Response<InboxBody> {
    let Ok(item_id) = ItemId::from_str(&id_str) else {
        return bad_request("invalid clip UUID");
    };
    let res = tokio::task::spawn_blocking(move || {
        let store = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cutoff = recent_or_saved_cutoff(&token, state.clock.now_unix_ms());
        let Some(item) = load_phone_visible_item(&store, item_id, cutoff)? else {
            return Ok::<Option<Vec<u8>>, shelf_store::StoreError>(None);
        };
        let Some(hash) = item_thumb_hash(&item) else {
            return Ok(None);
        };
        store.blobs().get_thumb(hash)
    })
    .await;

    match res {
        Ok(Ok(Some(bytes))) => {
            let mut resp = Response::new(full_body(bytes));
            *resp.status_mut() = StatusCode::OK;
            apply_security_headers(resp.headers_mut(), false);
            resp.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("image/webp"));
            resp
        }
        Ok(Ok(None)) => not_found_json("thumbnail not found"),
        Ok(Err(err)) => internal_error("item_thumb", &err),
        Err(err) => internal_error("item_thumb_join", &err),
    }
}

enum RawReadOutcome {
    Found {
        bytes: Vec<u8>,
        mime: String,
        short_id: String,
    },
    TooLarge,
    NotFound,
}

pub(super) async fn handle_item_raw(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    id_str: String,
) -> Response<InboxBody> {
    let Ok(item_id) = ItemId::from_str(&id_str) else {
        return bad_request("invalid clip UUID");
    };
    let res = tokio::task::spawn_blocking(move || {
        let store = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cutoff = recent_or_saved_cutoff(&token, state.clock.now_unix_ms());
        let Some(item) = load_phone_visible_item(&store, item_id, cutoff)? else {
            return Ok::<RawReadOutcome, shelf_store::StoreError>(RawReadOutcome::NotFound);
        };
        let Some(rep) = primary_representation(&item) else {
            return Ok(RawReadOutcome::NotFound);
        };
        if rep.byte_size > MAX_MEDIA_BODY_BYTES as u64 {
            return Ok(RawReadOutcome::TooLarge);
        }
        let Some((bytes, truncated)) =
            store.content_prefix(item.id, rep.blob_hash, MAX_MEDIA_BODY_BYTES)?
        else {
            return Ok(RawReadOutcome::NotFound);
        };
        if truncated {
            return Ok(RawReadOutcome::TooLarge);
        }
        Ok(RawReadOutcome::Found {
            bytes,
            mime: rep.mime.clone(),
            short_id: short_id(item.id),
        })
    })
    .await;

    match res {
        Ok(Ok(RawReadOutcome::Found {
            bytes,
            mime,
            short_id: sid,
        })) => {
            let (safe_mime, ext, attachment) = safe_download_mime(&mime);
            let mut resp = Response::new(full_body(bytes));
            *resp.status_mut() = StatusCode::OK;
            apply_security_headers(resp.headers_mut(), false);
            resp.headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static(safe_mime));
            if attachment {
                let disp = format!("attachment; filename=\"shelf-{sid}.{ext}\"");
                if let Ok(hv) = HeaderValue::from_str(&disp) {
                    resp.headers_mut().insert(CONTENT_DISPOSITION, hv);
                }
            }
            resp
        }
        Ok(Ok(RawReadOutcome::TooLarge)) => json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &json!({
                "error": "payload_too_large",
                "message": "clip exceeds 16 MiB mobile download limit"
            }),
            &[],
        ),
        Ok(Ok(RawReadOutcome::NotFound)) => {
            not_found_json("clip bytes unavailable on this machine")
        }
        Ok(Err(err)) => internal_error("item_raw", &err),
        Err(err) => internal_error("item_raw_join", &err),
    }
}

enum PostSingleOutcome {
    View {
        id: ItemId,
        view: Box<InboxItemView>,
        deduplicated: bool,
        notify_id: Option<ItemId>,
    },
    MinimalReceipt {
        id: ItemId,
        kind: ContentKind,
        byte_size: u64,
        replayed: bool,
        notify_id: Option<ItemId>,
    },
    IdempotencyConflict,
    IdempotencyGone,
    Empty,
}

enum PostWriteOutcome {
    Single(PostSingleOutcome),
    Batch {
        entries: Vec<Value>,
        handful: Option<Value>,
        notify_ids: Vec<ItemId>,
        first_id: Option<ItemId>,
        all_deduplicated: bool,
        had_conflict: bool,
    },
    TokenRevoked,
}

pub(super) async fn handle_post_clip(
    req: Request<Incoming>,
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    raw_bearer: String,
) -> (Response<InboxBody>, Option<ItemId>) {
    let raw_ct = req
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/plain")
        .to_owned();
    let media_type = raw_ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let header_title = req
        .headers()
        .get("x-shelf-title")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let header_url = req
        .headers()
        .get("x-shelf-source-url")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let header_save = req
        .headers()
        .get("x-shelf-save")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            let trimmed = v.trim();
            trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
        });
    let header_idem = req
        .headers()
        .get("x-shelf-idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let max_body = match media_type.as_str() {
        "text/plain" | "" => MAX_TEXT_BODY_BYTES,
        "application/json" => MAX_JSON_BODY_BYTES,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif" => MAX_MEDIA_BODY_BYTES,
        "multipart/form-data" => MAX_MULTIPART_BODY_BYTES,
        _ => {
            return (
                json_response(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    &json!({
                        "error": "unsupported_media_type",
                        "message": format!("unsupported Content-Type {media_type:?}; use text/plain, application/json, multipart/form-data, image/png, image/jpeg, image/webp, or image/gif")
                    }),
                    &[],
                ),
                None,
            );
        }
    };

    // Bound simultaneous large upload buffers across connections.
    let Ok(upload_permit) = timeout(
        Duration::from_secs(5),
        Arc::clone(&state.upload_permits).acquire_owned(),
    )
    .await
    else {
        return (
            json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &json!({
                    "error": "busy",
                    "message": "too many concurrent uploads; retry shortly"
                }),
                &[],
            ),
            None,
        );
    };
    let Ok(_upload_permit) = upload_permit else {
        return (
            internal_error("upload_permit", &"upload semaphore closed"),
            None,
        );
    };

    let limited = Limited::new(req.into_body(), max_body);
    let body_bytes = match timeout(BODY_READ_TIMEOUT, limited.collect()).await {
        Ok(Ok(collected)) => collected.to_bytes(),
        Ok(Err(err)) => {
            if err.downcast_ref::<LengthLimitError>().is_some() {
                return (
                    json_response(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        &json!({
                            "error": "payload_too_large",
                            "message": format!("payload exceeds {max_body} byte limit")
                        }),
                        &[],
                    ),
                    None,
                );
            }
            return (
                bad_request(&format!("failed to read request body: {err}")),
                None,
            );
        }
        Err(_) => {
            return (
                json_response(
                    StatusCode::REQUEST_TIMEOUT,
                    &json!({
                        "error": "request_timeout",
                        "message": "timed out reading request body"
                    }),
                    &[],
                ),
                None,
            );
        }
    };

    if body_bytes.is_empty() {
        return (bad_request("request body must not be empty"), None);
    }

    let parsed_submission = match parse_clip_submission(
        &raw_ct,
        &media_type,
        &body_bytes,
        header_title,
        header_url,
        header_save,
        header_idem,
    ) {
        Ok(p) => p,
        Err((status, msg)) => {
            return (
                json_response(
                    status,
                    &json!({ "error": "invalid_clip", "message": msg }),
                    &[],
                ),
                None,
            );
        }
    };

    let write_state = Arc::clone(&state);
    let can_read = can_read_items(&token);
    let res = tokio::task::spawn_blocking(move || {
        let mut store = write_state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Re-verify token is still active after body streaming (up to 30 s).
        let Some(fresh_tok) = store.verify_inbox_token(&raw_bearer)? else {
            return Ok::<PostWriteOutcome, shelf_store::StoreError>(PostWriteOutcome::TokenRevoked);
        };
        if !fresh_tok.has_capability(InboxCapability::ClipWrite) {
            return Ok(PostWriteOutcome::TokenRevoked);
        }

        // Observe out-of-process settings updates (e.g. `shelf mirror` toggles) before ingesting.
        if let Err(err) = store.sync_cached_settings() {
            eprintln!("shelf inbox: cached settings sync failed: {err}");
        }

        match parsed_submission {
            ClipSubmission::Single(clip) => Ok(PostWriteOutcome::Single(ingest_one_clip(
                &mut store,
                &write_state,
                &fresh_tok,
                can_read,
                clip,
            )?)),
            ClipSubmission::Batch {
                clips,
                handful,
                title: batch_title,
                save: batch_save,
                idempotency_key: batch_idem,
            } => {
                // Reject duplicate non-empty per-item idempotency keys before any mutation.
                let mut seen_item_idems: HashSet<&str> = HashSet::with_capacity(clips.len());
                for clip in &clips {
                    if let Some(ref item_key) = clip.idempotency_key
                        && !seen_item_idems.insert(item_key.as_str())
                    {
                        return Ok(PostWriteOutcome::Batch {
                            entries: vec![json!({ "error": "duplicate_item_idempotency_key" })],
                            handful: None,
                            notify_ids: Vec::new(),
                            first_id: None,
                            all_deduplicated: false,
                            had_conflict: true,
                        });
                    }
                }

                // Compute canonical batch digest and per-item idempotency metadata before moving clips.
                let batch_digest_hex = batch_idem.as_ref().map(|_| {
                    canonical_batch_digest(handful, batch_title.as_deref(), batch_save, &clips)
                });
                let batch_receipt_key = batch_idem.as_deref().map(batch_receipt_idem_key);
                let batch_handful_key = batch_idem.as_deref().map(batch_handful_idem_key);
                let mut replay_keys: Vec<(String, String)> = Vec::with_capacity(clips.len());
                let mut eff_keys: Vec<Option<String>> = Vec::with_capacity(clips.len());
                let mut digest_hexes: Vec<String> = Vec::with_capacity(clips.len());
                let mut pasteboards: Vec<[Vec<RawRepresentation>; 1]> =
                    Vec::with_capacity(clips.len());
                let mut options_vec: Vec<IngestOptions> = Vec::with_capacity(clips.len());
                let mut roles: Vec<Option<String>> = Vec::with_capacity(clips.len());
                for (idx, clip) in clips.into_iter().enumerate() {
                    let digest_hex = hex_encode(&clip.digest());
                    let eff_key = clip
                        .idempotency_key
                        .or_else(|| batch_idem.as_deref().map(|k| batch_item_idem_key(k, idx)));
                    if let Some(ref key) = eff_key {
                        replay_keys.push((key.clone(), digest_hex.clone()));
                    }
                    eff_keys.push(eff_key);
                    digest_hexes.push(digest_hex);
                    options_vec.push(IngestOptions {
                        title_override: clip.title,
                        mark_saved: clip.save,
                        force_local_only: false,
                        bypass_privacy_policy: true,
                        defer_thumbnail: false,
                    });
                    roles.push(clip.role);
                    pasteboards.push([clip.representations]);
                }

                let slug = slugify_device(&fresh_tok.name);
                let id_suffix = fresh_tok.id.strip_prefix("tok_").unwrap_or(&fresh_tok.id);
                let bundle_id = format!("phone.{slug}.{id_suffix}");
                let source = IngestSourceApp {
                    bundle_id: bundle_id.clone(),
                    name: fresh_tok.name.clone(),
                    accent_argb: None,
                    icon_png: None,
                };
                let actor = ActorMeta {
                    kind: ActorKind::Human,
                    attestation: ActorAttestation::PeerAsserted,
                    name: Some(fresh_tok.name.clone()),
                    bundle_id: Some(bundle_id.clone()),
                };

                let entries_req: Vec<BatchIngestEntry<'_>> = (0..pasteboards.len())
                    .map(|idx| BatchIngestEntry {
                        pasteboard_items: &pasteboards[idx],
                        source_app: Some(&source),
                        options: &options_vec[idx],
                        actor: Some(&actor),
                        provenance: None,
                        idempotency: eff_keys[idx].as_deref().map(|key| InboxIdempotencySpec {
                            token_id: &fresh_tok.id,
                            key,
                            payload_hash: &digest_hexes[idx],
                        }),
                        role: roles[idx].as_deref(),
                    })
                    .collect();
                let handful_spec = handful.then_some(BatchHandfulSpec {
                    title: batch_title.as_deref(),
                    mark_saved: batch_save,
                    source_app: Some(&source),
                    actor: Some(&actor),
                    provenance: None,
                    idempotency_token_id: batch_idem.as_ref().map(|_| fresh_tok.id.as_str()),
                    idempotency_key: batch_handful_key.as_deref(),
                });
                let batch_idempotency =
                    match (batch_receipt_key.as_deref(), batch_digest_hex.as_deref()) {
                        (Some(key), Some(payload_hash)) => Some(InboxIdempotencySpec {
                            token_id: &fresh_tok.id,
                            key,
                            payload_hash,
                        }),
                        _ => None,
                    };

                match ingest_batch_with_idempotency(
                    &mut store,
                    &entries_req,
                    handful_spec.as_ref(),
                    batch_idempotency,
                    &PrivacyPolicy::default(),
                    &write_state.device_id,
                    write_state.clock.as_ref(),
                )? {
                    BatchIngestOutcome::BatchIdempotencyHit(receipt) => build_batch_replay_outcome(
                        &store,
                        &write_state,
                        &fresh_tok,
                        can_read,
                        handful,
                        receipt,
                        &replay_keys,
                    ),
                    BatchIngestOutcome::IdempotencyConflict => Ok(PostWriteOutcome::Batch {
                        entries: vec![json!({ "error": "idempotency_conflict" })],
                        handful: None,
                        notify_ids: Vec::new(),
                        first_id: None,
                        all_deduplicated: false,
                        had_conflict: true,
                    }),
                    BatchIngestOutcome::Committed {
                        entries: committed_entries,
                        handful: handful_out,
                        all_deduplicated,
                    } => {
                        let policy = phone_read_policy(&store)?;
                        let ctx = BatchProjectCtx {
                            state: &write_state,
                            token: &fresh_tok,
                            can_read,
                            policy: &policy,
                            bundle_id: &bundle_id,
                        };
                        let mut entries = Vec::with_capacity(committed_entries.len());
                        let mut notify_ids = Vec::with_capacity(
                            committed_entries.len() + usize::from(handful_out.is_some()),
                        );
                        let mut first_entry_id: Option<ItemId> = None;
                        let mut had_conflict = false;
                        for entry in committed_entries {
                            if let Some(proj) = project_batch_entry(&mut store, &ctx, entry, None)?
                            {
                                if first_entry_id.is_none() {
                                    first_entry_id = proj.item_id;
                                }
                                if let Some(nid) = proj.notify_id {
                                    notify_ids.push(nid);
                                }
                                had_conflict |= proj.had_conflict;
                                entries.push(proj.payload);
                            }
                        }
                        let mut handful_id: Option<ItemId> = None;
                        let mut handful_json: Option<Value> = None;
                        if let Some(hf) = handful_out
                            && let Some(proj) =
                                project_batch_entry(&mut store, &ctx, hf.entry, Some(&hf.members))?
                        {
                            handful_id = proj.item_id;
                            if let Some(nid) = proj.notify_id {
                                notify_ids.push(nid);
                            }
                            had_conflict |= proj.had_conflict;
                            handful_json = Some(proj.payload);
                        }
                        Ok(PostWriteOutcome::Batch {
                            entries,
                            handful: handful_json,
                            notify_ids,
                            first_id: if handful { handful_id } else { first_entry_id },
                            all_deduplicated,
                            had_conflict,
                        })
                    }
                }
            }
        }
    })
    .await;

    // Notify desktop listener via bounded `spawn_blocking` and wake SSE streams outside locks.
    match res {
        Ok(Ok(PostWriteOutcome::Single(PostSingleOutcome::View {
            id,
            view,
            deduplicated,
            notify_id,
        }))) => {
            let listener_notified = match notify_id {
                Some(item_id) => {
                    notify_listener_async(
                        state.data_dir.clone(),
                        ShelfNotifyEvent::ItemStored {
                            item_id,
                            copied_live: false,
                        },
                    )
                    .await
                }
                None => false,
            };
            if notify_id.is_some() {
                state.wake_events();
            }
            (
                json_response(
                    if deduplicated {
                        StatusCode::OK
                    } else {
                        StatusCode::CREATED
                    },
                    &json!({
                        "item": view,
                        "deduplicated": deduplicated,
                        "listener_notified": listener_notified,
                    }),
                    &[],
                ),
                Some(id),
            )
        }
        Ok(Ok(PostWriteOutcome::Single(PostSingleOutcome::MinimalReceipt {
            id,
            kind,
            byte_size,
            replayed,
            notify_id,
        }))) => {
            let listener_notified = match notify_id {
                Some(item_id) => {
                    notify_listener_async(
                        state.data_dir.clone(),
                        ShelfNotifyEvent::ItemStored {
                            item_id,
                            copied_live: false,
                        },
                    )
                    .await
                }
                None => false,
            };
            if notify_id.is_some() {
                state.wake_events();
            }
            let mut body = json!({
                "item": {
                    "id": id.to_string(),
                    "short_id": short_id(id),
                    "kind": kind,
                    "byte_size": byte_size,
                },
                "stored": true,
                "listener_notified": listener_notified,
            });
            if replayed {
                body["deduplicated"] = json!(true);
            }
            (
                json_response(
                    if replayed {
                        StatusCode::OK
                    } else {
                        StatusCode::CREATED
                    },
                    &body,
                    &[],
                ),
                Some(id),
            )
        }
        Ok(Ok(PostWriteOutcome::Batch {
            entries,
            handful,
            notify_ids,
            first_id,
            all_deduplicated,
            had_conflict,
        })) => {
            let has_new = !notify_ids.is_empty();
            let listener_notified =
                notify_listeners_async(state.data_dir.clone(), notify_ids).await;
            if has_new {
                state.wake_events();
            }
            let status = if had_conflict {
                StatusCode::CONFLICT
            } else if all_deduplicated {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            let mut payload = json!({
                "count": entries.len(),
                "items": entries,
                "deduplicated": all_deduplicated,
                "listener_notified": listener_notified,
            });
            if let Some(handful_payload) = handful {
                payload["handful"] = handful_payload;
            }
            (json_response(status, &payload, &[]), first_id)
        }
        Ok(Ok(PostWriteOutcome::Single(PostSingleOutcome::IdempotencyConflict))) => (
            json_response(
                StatusCode::CONFLICT,
                &json!({
                    "error": "idempotency_conflict",
                    "message": "idempotency key was already used with a different clip payload"
                }),
                &[],
            ),
            None,
        ),
        Ok(Ok(PostWriteOutcome::Single(PostSingleOutcome::IdempotencyGone))) => (
            json_response(
                StatusCode::GONE,
                &json!({
                    "error": "clip_deleted",
                    "message": "clip previously created with this idempotency key has been deleted"
                }),
                &[],
            ),
            None,
        ),
        Ok(Ok(PostWriteOutcome::TokenRevoked)) => {
            (unauthorized("invalid or revoked device token"), None)
        }
        Ok(Ok(PostWriteOutcome::Single(PostSingleOutcome::Empty))) => {
            (bad_request("clip payload was empty or skipped"), None)
        }
        Ok(Err(err)) => (internal_error("post_clip", &err), None),
        Err(err) => (internal_error("post_clip_join", &err), None),
    }
}

fn item_total_bytes(item: &shelf_protocol::ClipItem) -> u64 {
    item.representations
        .iter()
        .map(|r| r.byte_size)
        .fold(0u64, u64::saturating_add)
}

struct BatchProjectCtx<'a> {
    state: &'a InboxState,
    token: &'a InboxTokenRecord,
    can_read: bool,
    policy: &'a AgentPolicy,
    bundle_id: &'a str,
}

struct BatchEntryProjection {
    payload: Value,
    item_id: Option<ItemId>,
    notify_id: Option<ItemId>,
    had_conflict: bool,
}

fn project_batch_entry(
    store: &mut ShelfStore,
    ctx: &BatchProjectCtx<'_>,
    entry: BatchEntryOutcome,
    handful_members: Option<&[shelf_protocol::HandfulMember]>,
) -> Result<Option<BatchEntryProjection>, shelf_store::StoreError> {
    match entry {
        BatchEntryOutcome::Stored {
            item, deduplicated, ..
        } => {
            let event_kind = if deduplicated {
                ClipEventKind::CopiedAgain
            } else {
                ClipEventKind::Copied
            };
            drop(store.record_event(&ClipEvent {
                at_ms: ctx.state.clock.now_unix_ms(),
                item_id: Some(item.id),
                kind: event_kind,
                app_bundle_id: Some(ctx.bundle_id.to_owned()),
                app_name: Some(ctx.token.name.clone()),
                detail: Some("inbox".to_owned()),
            }));
            let notify_id = (!deduplicated).then_some(item.id);
            let readable = ctx.can_read
                && ctx.policy.can_read_item(
                    item.is_local_only,
                    item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
                );
            let item_view = if readable {
                build_item_views(
                    store,
                    &ctx.state.device_id,
                    std::slice::from_ref(&item),
                    Some(NOW_INLINE_TEXT_BYTES),
                    true,
                )?
                .into_iter()
                .next()
            } else {
                None
            };
            let byte_size = item_total_bytes(&item);
            let payload = match (item_view, handful_members) {
                (Some(view), Some(members)) => json!({ "item": view, "members": members }),
                (Some(view), None) => json!({
                    "item": view,
                    "deduplicated": deduplicated,
                }),
                (None, Some(members)) => json!({
                    "item": {
                        "id": item.id.to_string(),
                        "short_id": short_id(item.id),
                        "kind": item.kind,
                        "byte_size": byte_size,
                    },
                    "members": members,
                }),
                (None, None) => json!({
                    "item": {
                        "id": item.id.to_string(),
                        "short_id": short_id(item.id),
                        "kind": item.kind,
                        "byte_size": byte_size,
                    },
                    "stored": true,
                    "deduplicated": deduplicated,
                }),
            };
            Ok(Some(BatchEntryProjection {
                payload,
                item_id: Some(item.id),
                notify_id,
                had_conflict: false,
            }))
        }
        BatchEntryOutcome::IdempotencyHit(record) => {
            match idempotency_hit_outcome(store, ctx.state, ctx.token, &record)? {
                PostSingleOutcome::View {
                    id,
                    view,
                    deduplicated,
                    ..
                } => {
                    let payload = match handful_members {
                        Some(members) => json!({ "item": view, "members": members }),
                        None => json!({ "item": view, "deduplicated": deduplicated }),
                    };
                    Ok(Some(BatchEntryProjection {
                        payload,
                        item_id: Some(id),
                        notify_id: None,
                        had_conflict: false,
                    }))
                }
                PostSingleOutcome::MinimalReceipt {
                    id,
                    kind,
                    byte_size,
                    replayed,
                    ..
                } => {
                    let item_json = json!({
                        "id": id.to_string(),
                        "short_id": short_id(id),
                        "kind": kind,
                        "byte_size": byte_size,
                    });
                    let payload = match handful_members {
                        Some(members) => json!({ "item": item_json, "members": members }),
                        None => json!({
                            "item": item_json,
                            "stored": true,
                            "deduplicated": replayed,
                        }),
                    };
                    Ok(Some(BatchEntryProjection {
                        payload,
                        item_id: Some(id),
                        notify_id: None,
                        had_conflict: false,
                    }))
                }
                PostSingleOutcome::IdempotencyGone => {
                    let payload = match handful_members {
                        Some(members) => json!({ "error": "clip_deleted", "members": members }),
                        None => json!({ "error": "clip_deleted" }),
                    };
                    Ok(Some(BatchEntryProjection {
                        payload,
                        item_id: None,
                        notify_id: None,
                        had_conflict: false,
                    }))
                }
                PostSingleOutcome::IdempotencyConflict => Ok(Some(BatchEntryProjection {
                    payload: json!({ "error": "idempotency_conflict" }),
                    item_id: None,
                    notify_id: None,
                    had_conflict: true,
                })),
                PostSingleOutcome::Empty => Ok(None),
            }
        }
        BatchEntryOutcome::Empty
        | BatchEntryOutcome::Unreadable { .. }
        | BatchEntryOutcome::SkippedByPrivacy => Ok(None),
    }
}

fn idempotency_hit_outcome(
    store: &ShelfStore,
    state: &InboxState,
    token: &InboxTokenRecord,
    record: &InboxIdempotencyRecord,
) -> Result<PostSingleOutcome, shelf_store::StoreError> {
    let can_read = can_read_items(token);
    if !can_read {
        return Ok(PostSingleOutcome::MinimalReceipt {
            id: record.item_id,
            kind: record.kind,
            byte_size: record.byte_size,
            replayed: true,
            notify_id: None,
        });
    }
    let Some(item) = store.get_item(record.item_id)? else {
        return Ok(PostSingleOutcome::IdempotencyGone);
    };
    if item.deleted_at_ms.is_some() {
        return Ok(PostSingleOutcome::IdempotencyGone);
    }
    let policy = phone_read_policy(store)?;
    let cutoff = recent_or_saved_cutoff(token, state.clock.now_unix_ms());
    let allowed_age = cutoff.is_none_or(|c| item.updated_at_ms >= c || item.is_saved);
    if !allowed_age
        || !policy.can_read_item(
            item.is_local_only,
            item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
        )
    {
        return Ok(PostSingleOutcome::MinimalReceipt {
            id: record.item_id,
            kind: record.kind,
            byte_size: record.byte_size,
            replayed: true,
            notify_id: None,
        });
    }
    let views = build_item_views(
        store,
        &state.device_id,
        std::slice::from_ref(&item),
        Some(NOW_INLINE_TEXT_BYTES),
        true,
    )?;
    let Some(view) = views.into_iter().next() else {
        return Ok(PostSingleOutcome::IdempotencyGone);
    };
    Ok(PostSingleOutcome::View {
        id: item.id,
        view: Box::new(view),
        deduplicated: true,
        notify_id: None,
    })
}

fn ingest_one_clip(
    store: &mut ShelfStore,
    state: &InboxState,
    token: &InboxTokenRecord,
    can_read: bool,
    clip: ParsedClip,
) -> Result<PostSingleOutcome, shelf_store::StoreError> {
    let payload_digest_hex = hex_encode(&clip.digest());

    let slug = slugify_device(&token.name);
    let id_suffix = token.id.strip_prefix("tok_").unwrap_or(&token.id);
    let bundle_id = format!("phone.{slug}.{id_suffix}");
    let source = IngestSourceApp {
        bundle_id: bundle_id.clone(),
        name: token.name.clone(),
        accent_argb: None,
        icon_png: None,
    };
    let actor = ActorMeta {
        kind: ActorKind::Human,
        attestation: ActorAttestation::PeerAsserted,
        name: Some(token.name.clone()),
        bundle_id: Some(bundle_id.clone()),
    };
    let ingest_options = IngestOptions {
        title_override: clip.title,
        mark_saved: clip.save,
        force_local_only: false,
        bypass_privacy_policy: true,
        defer_thumbnail: false,
    };
    let pasteboard_items = [clip.representations];
    let meta = IngestMeta {
        options: &ingest_options,
        actor: Some(&actor),
        provenance: None,
    };

    // Single-transaction atomic idempotency check + ingest + idempotency record.
    let idempotency = clip
        .idempotency_key
        .as_deref()
        .map(|key| InboxIdempotencySpec {
            token_id: &token.id,
            key,
            payload_hash: &payload_digest_hex,
        });
    let (item, deduplicated) = match ingest_clipboard_items_with_idempotency(
        store,
        &pasteboard_items,
        Some(&source),
        &PrivacyPolicy::default(),
        &state.device_id,
        state.clock.as_ref(),
        &meta,
        idempotency,
    )? {
        AtomicInboxIngestOutcome::IdempotencyConflict => {
            return Ok(PostSingleOutcome::IdempotencyConflict);
        }
        AtomicInboxIngestOutcome::IdempotencyHit(record) => {
            return idempotency_hit_outcome(store, state, token, &record);
        }
        AtomicInboxIngestOutcome::Stored {
            item, deduplicated, ..
        } => (item, deduplicated),
        AtomicInboxIngestOutcome::Empty
        | AtomicInboxIngestOutcome::Unreadable { .. }
        | AtomicInboxIngestOutcome::SkippedByPrivacy => {
            return Ok(PostSingleOutcome::Empty);
        }
    };

    let event_kind = if deduplicated {
        ClipEventKind::CopiedAgain
    } else {
        ClipEventKind::Copied
    };
    drop(store.record_event(&ClipEvent {
        at_ms: state.clock.now_unix_ms(),
        item_id: Some(item.id),
        kind: event_kind,
        app_bundle_id: Some(bundle_id),
        app_name: Some(token.name.clone()),
        detail: Some("inbox".to_owned()),
    }));

    let total_bytes = item_total_bytes(&item);

    // Write-only tokens and deductions matching blocked bundles never return pre-existing metadata.
    let policy = phone_read_policy(store)?;
    let readable = can_read
        && policy.can_read_item(
            item.is_local_only,
            item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
        );
    if !readable {
        return Ok(PostSingleOutcome::MinimalReceipt {
            id: item.id,
            kind: item.kind,
            byte_size: total_bytes,
            replayed: false,
            notify_id: Some(item.id),
        });
    }

    let views = build_item_views(
        store,
        &state.device_id,
        std::slice::from_ref(&item),
        Some(NOW_INLINE_TEXT_BYTES),
        true,
    )?;
    let Some(view) = views.into_iter().next() else {
        return Ok(PostSingleOutcome::MinimalReceipt {
            id: item.id,
            kind: item.kind,
            byte_size: total_bytes,
            replayed: false,
            notify_id: Some(item.id),
        });
    };
    Ok(PostSingleOutcome::View {
        id: item.id,
        view: Box::new(view),
        deduplicated,
        notify_id: Some(item.id),
    })
}

#[derive(Debug, Deserialize)]
struct TriggerInput {
    action: String,
    #[serde(default)]
    item_id: Option<String>,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    require_listener: bool,
    #[serde(default)]
    request_id: Option<String>,
}

pub(super) async fn handle_trigger(
    req: Request<Incoming>,
    state: Arc<InboxState>,
    _token: InboxTokenRecord,
    raw_bearer: String,
) -> (Response<InboxBody>, Option<ItemId>) {
    let header_request_id = match req.headers().get("idempotency-key") {
        None => None,
        Some(raw) => match raw.to_str() {
            Ok(s) => match validate_trigger_request_id(s.trim()) {
                Ok(id) => Some(id),
                Err(msg) => return (bad_request(&msg), None),
            },
            Err(_) => {
                return (
                    bad_request("Idempotency-Key header must be valid ASCII"),
                    None,
                );
            }
        },
    };
    let body_bytes = match read_bounded_json_body(req).await {
        Ok(b) => b,
        Err(resp) => return (resp, None),
    };
    let input: TriggerInput = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(e) => return (bad_request(&format!("invalid JSON body: {e}")), None),
    };
    let body_request_id = match input.request_id {
        None => None,
        Some(raw) => match validate_trigger_request_id(&raw) {
            Ok(id) => Some(id),
            Err(msg) => return (bad_request(&msg), None),
        },
    };
    let request_id = match (header_request_id, body_request_id) {
        (Some(h), Some(b)) if h != b => {
            return (
                bad_request("request_id in body conflicts with Idempotency-Key header"),
                None,
            );
        }
        (Some(h), _) => Some(h),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let action = input.action.trim().to_ascii_lowercase();
    if !ALLOWED_TRIGGER_ACTIONS.contains(&action.as_str()) {
        return (
            bad_request(&format!(
                "invalid trigger action {action:?}; allowed actions: {}",
                ALLOWED_TRIGGER_ACTIONS.join(", ")
            )),
            None,
        );
    }
    let item_id = match input
        .item_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match ItemId::from_str(raw) {
            Ok(id) => Some(id),
            Err(_) => return (bad_request("invalid item_id UUID"), None),
        },
        None => None,
    };
    let detail = match input.detail {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.chars().count() > MAX_TRIGGER_DETAIL_CHARS
                || trimmed.chars().any(char::is_control)
            {
                return (
                    bad_request(&format!(
                        "detail must be at most {MAX_TRIGGER_DETAIL_CHARS} printable characters"
                    )),
                    None,
                );
            } else {
                Some(trimmed.to_owned())
            }
        }
        None => None,
    };

    let work_state = Arc::clone(&state);
    let action_for_store = action.clone();
    let require_listener = input.require_listener;
    let request_id_for_store = request_id.clone();
    let res = tokio::task::spawn_blocking(move || {
        let store = work_state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        store.record_inbox_trigger_with_request_id(
            &raw_bearer,
            &action_for_store,
            item_id,
            detail.as_deref(),
            require_listener,
            request_id_for_store.as_deref(),
            work_state.clock.as_ref(),
        )
    })
    .await;

    match res {
        Ok(Ok(AtomicInboxTriggerOutcome::NoListener)) => (
            json_response(
                StatusCode::OK,
                &json!({
                    "recorded": false,
                    "action": action,
                    "item_id": item_id.map(|id| id.to_string()),
                    "listener_notified": false,
                    "active_listeners": [],
                    "active_listener_count": 0,
                }),
                &[],
            ),
            item_id,
        ),
        Ok(Ok(AtomicInboxTriggerOutcome::Deduplicated {
            event: ev,
            active_listeners,
        })) => {
            let active_listener_count = active_listeners.len();
            let mut body = json!({
                "recorded": true,
                "deduplicated": true,
                "seq": ev.seq,
                "event_id": ev.event_id,
                "action": action,
                "item_id": ev.item_id.map(|id| id.to_string()),
                "at_ms": ev.at_ms,
                "listener_notified": false,
                "desktop_notified": false,
                "active_listeners": active_listeners,
                "active_listener_count": active_listener_count,
            });
            if let Some(req_id) = request_id {
                body["request_id"] = json!(req_id);
            }
            (json_response(StatusCode::OK, &body, &[]), ev.item_id)
        }
        Ok(Ok(AtomicInboxTriggerOutcome::RequestIdConflict)) => (
            json_response(
                StatusCode::CONFLICT,
                &json!({
                    "error": "request_id_conflict",
                    "message": "request_id was already used with a different trigger payload"
                }),
                &[],
            ),
            None,
        ),
        Ok(Ok(AtomicInboxTriggerOutcome::Recorded {
            event: ev,
            active_listeners,
        })) => {
            let desktop_notified = notify_listener_async(
                state.data_dir.clone(),
                ShelfNotifyEvent::Trigger {
                    source: ev.source.clone().unwrap_or_else(|| action.clone()),
                    item_id: ev.item_id,
                    seq: ev.seq,
                    event_id: ev.event_id.clone(),
                },
            )
            .await;
            state.wake_events();
            let active_listener_count = active_listeners.len();
            let mut body = json!({
                "recorded": true,
                "seq": ev.seq,
                "event_id": ev.event_id,
                "action": action,
                "item_id": ev.item_id.map(|id| id.to_string()),
                "at_ms": ev.at_ms,
                "listener_notified": desktop_notified,
                "desktop_notified": desktop_notified,
                "active_listeners": active_listeners,
                "active_listener_count": active_listener_count,
            });
            if let Some(req_id) = request_id {
                body["request_id"] = json!(req_id);
                body["deduplicated"] = json!(false);
            }
            (json_response(StatusCode::CREATED, &body, &[]), ev.item_id)
        }
        Ok(Ok(AtomicInboxTriggerOutcome::ItemNotFound)) => {
            (not_found_json("clip not found"), item_id)
        }
        Ok(Ok(AtomicInboxTriggerOutcome::TokenRevoked)) => {
            (unauthorized("invalid or revoked device token"), None)
        }
        Ok(Err(err)) => (internal_error("trigger", &err), None),
        Err(err) => (internal_error("trigger_join", &err), None),
    }
}

#[derive(Debug, Deserialize)]
struct HandoffInput {
    item_id: String,
    to_device: String,
    #[serde(default)]
    ttl_secs: Option<u64>,
}

pub(super) async fn handle_post_handoff(
    req: Request<Incoming>,
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    raw_bearer: String,
) -> (Response<InboxBody>, Option<ItemId>) {
    let body_bytes = match read_bounded_json_body(req).await {
        Ok(b) => b,
        Err(resp) => return (resp, None),
    };
    let input: HandoffInput = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(e) => return (bad_request(&format!("invalid JSON body: {e}")), None),
    };
    let Ok(item_id) = ItemId::from_str(input.item_id.trim()) else {
        return (bad_request("invalid item_id UUID"), None);
    };
    let to_device = match shelf_store::validate_token_name(&input.to_device) {
        Ok(v) => v,
        Err(msg) => return (bad_request(&format!("invalid to_device: {msg}")), None),
    };
    let ttl_secs = input.ttl_secs.unwrap_or(0);

    let work_state = Arc::clone(&state);
    let res = tokio::task::spawn_blocking(move || {
        let mut store = work_state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(fresh_tok) = store.verify_inbox_token(&raw_bearer)? else {
            return Ok::<HandoffOutcome, shelf_store::StoreError>(HandoffOutcome::TokenRevoked);
        };
        if !fresh_tok.has_capability(InboxCapability::HandoffOffer) {
            return Ok(HandoffOutcome::TokenRevoked);
        }
        let cutoff = recent_or_saved_cutoff(&fresh_tok, work_state.clock.now_unix_ms());
        if load_phone_visible_item(&store, item_id, cutoff)?.is_none() {
            return Ok(HandoffOutcome::ItemNotFound);
        }
        // Creates a target-owned offer only; never writes the host's live clipboard.
        let offer = store.create_handoff_offer(
            item_id,
            &token.name,
            &to_device,
            ttl_secs,
            work_state.clock.as_ref(),
        )?;
        Ok(HandoffOutcome::Created(offer))
    })
    .await;

    match res {
        Ok(Ok(HandoffOutcome::Created(offer))) => {
            state.wake_events();
            (
                json_response(StatusCode::CREATED, &json!(offer), &[]),
                Some(item_id),
            )
        }
        Ok(Ok(HandoffOutcome::ItemNotFound)) => (not_found_json("clip not found"), Some(item_id)),
        Ok(Ok(HandoffOutcome::TokenRevoked)) => {
            (unauthorized("invalid or revoked device token"), None)
        }
        Ok(Err(err)) => (internal_error("post_handoff", &err), None),
        Err(err) => (internal_error("post_handoff_join", &err), None),
    }
}

enum HandoffOutcome {
    Created(shelf_store::HandoffOfferRecord),
    ItemNotFound,
    TokenRevoked,
}

pub(super) async fn handle_get_handoff(
    state: Arc<InboxState>,
    token: InboxTokenRecord,
    params: HashMap<String, String>,
) -> Response<InboxBody> {
    let to_device = params
        .get("to_device")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let include_inactive = params
        .get("include_inactive")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    let res = tokio::task::spawn_blocking(move || {
        let mut store = state
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let offers = store.list_handoff_offers(
            to_device.as_deref(),
            include_inactive,
            state.clock.as_ref(),
        )?;
        let policy = phone_read_policy(&store)?;
        let cutoff = recent_or_saved_cutoff(&token, state.clock.now_unix_ms());
        let mut visible = Vec::with_capacity(offers.len());
        for offer in offers {
            if offer.to_device != token.name && offer.from_device != token.name {
                continue;
            }
            if item_visible_under_policy(&store, &policy, offer.item_id, cutoff)?.is_some() {
                visible.push(offer);
            }
        }
        Ok::<Vec<shelf_store::HandoffOfferRecord>, shelf_store::StoreError>(visible)
    })
    .await;

    match res {
        Ok(Ok(offers)) => json_response(
            StatusCode::OK,
            &json!({
                "count": offers.len(),
                "offers": offers,
            }),
            &[],
        ),
        Ok(Err(err)) => internal_error("get_handoff", &err),
        Err(err) => internal_error("get_handoff_join", &err),
    }
}

async fn read_bounded_json_body(req: Request<Incoming>) -> Result<Bytes, Response<InboxBody>> {
    let limited = Limited::new(req.into_body(), MAX_CONTROL_BODY_BYTES);
    let body = match timeout(BODY_READ_TIMEOUT, limited.collect()).await {
        Ok(Ok(collected)) => collected.to_bytes(),
        Ok(Err(err)) => {
            if err.downcast_ref::<LengthLimitError>().is_some() {
                return Err(json_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    &json!({
                        "error": "payload_too_large",
                        "message": format!("request body exceeds {MAX_CONTROL_BODY_BYTES} byte limit")
                    }),
                    &[],
                ));
            }
            return Err(bad_request(&format!("failed to read request body: {err}")));
        }
        Err(_) => {
            return Err(json_response(
                StatusCode::REQUEST_TIMEOUT,
                &json!({
                    "error": "request_timeout",
                    "message": "timed out reading request body"
                }),
                &[],
            ));
        }
    };
    if body.is_empty() {
        return Err(bad_request("request body must not be empty"));
    }
    Ok(body)
}

fn batch_idem_hash_prefix(batch_idem: &str) -> String {
    let hash = hash_bytes(batch_idem.as_bytes());
    let mut prefix = [0u8; 16];
    prefix.copy_from_slice(&hash.0[..16]);
    hex_encode(&prefix)
}

fn batch_receipt_idem_key(batch_idem: &str) -> String {
    format!("b:{}:receipt", batch_idem_hash_prefix(batch_idem))
}

fn batch_item_idem_key(batch_idem: &str, idx: usize) -> String {
    format!("b:{}:{idx}", batch_idem_hash_prefix(batch_idem))
}

fn batch_handful_idem_key(batch_idem: &str) -> String {
    format!("b:{}:handful", batch_idem_hash_prefix(batch_idem))
}

fn push_opt_str(buf: &mut Vec<u8>, opt: Option<&str>) {
    match opt {
        Some(s) => {
            buf.push(1);
            buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
            buf.extend_from_slice(s.as_bytes());
        }
        None => buf.push(0),
    }
}

fn canonical_batch_digest(
    handful: bool,
    batch_title: Option<&str>,
    batch_save: bool,
    clips: &[ParsedClip],
) -> String {
    let mut buf = Vec::with_capacity(128 + clips.len() * 64);
    buf.extend_from_slice(b"shelf-batch-v1\0");
    buf.push(u8::from(handful));
    push_opt_str(&mut buf, batch_title);
    buf.push(u8::from(batch_save));
    buf.extend_from_slice(&(clips.len() as u64).to_le_bytes());
    for clip in clips {
        buf.extend_from_slice(&clip.digest());
        push_opt_str(&mut buf, clip.role.as_deref());
        push_opt_str(&mut buf, clip.title.as_deref());
        let url_bytes = clip
            .representations
            .iter()
            .find(|r| r.uti == SOURCE_URL_UTI)
            .map(|r| r.bytes.as_slice());
        match url_bytes {
            Some(u) => {
                buf.push(1);
                buf.extend_from_slice(&(u.len() as u64).to_le_bytes());
                buf.extend_from_slice(u);
            }
            None => buf.push(0),
        }
        buf.push(u8::from(clip.save));
        push_opt_str(&mut buf, clip.idempotency_key.as_deref());
    }
    hash_bytes(&buf).to_hex()
}

fn build_batch_replay_outcome(
    store: &ShelfStore,
    state: &InboxState,
    token: &InboxTokenRecord,
    can_read: bool,
    handful: bool,
    receipt: InboxIdempotencyRecord,
    replay_keys: &[(String, String)],
) -> Result<PostWriteOutcome, shelf_store::StoreError> {
    let policy = phone_read_policy(store)?;
    let cutoff = recent_or_saved_cutoff(token, state.clock.now_unix_ms());
    let mut entries = Vec::with_capacity(replay_keys.len());
    let mut handful_json: Option<Value> = None;

    if handful {
        let handful_item = if can_read {
            item_visible_under_policy(store, &policy, receipt.item_id, cutoff)?
        } else {
            None
        };
        if let Some(hf_item) = handful_item {
            let mut hf_view_opt = build_item_views(
                store,
                &state.device_id,
                std::slice::from_ref(&hf_item),
                Some(NOW_INLINE_TEXT_BYTES),
                true,
            )?
            .into_iter()
            .next();
            let mut manifest_opt: Option<HandfulManifest> = None;
            if let Some(rep) = hf_item
                .representations
                .iter()
                .find(|r| r.uti == HANDFUL_UTI)
                && let Some((bytes, truncated)) =
                    store.content_prefix(hf_item.id, rep.blob_hash, MAX_HANDFUL_MANIFEST_BYTES)?
                && !truncated
            {
                manifest_opt = HandfulManifest::from_json_bytes(&bytes).ok();
            }

            if let Some(ref manifest) = manifest_opt {
                let mut filtered_views = Vec::with_capacity(manifest.members.len());
                for member in &manifest.members {
                    if let Some(member_item) =
                        item_visible_under_policy(store, &policy, member.item_id, cutoff)?
                        && let Some(member_view) = build_item_views(
                            store,
                            &state.device_id,
                            std::slice::from_ref(&member_item),
                            Some(NOW_INLINE_TEXT_BYTES),
                            true,
                        )?
                        .into_iter()
                        .next()
                    {
                        filtered_views.push(HandfulMemberView {
                            item_id: member.item_id.to_string(),
                            short_id: short_id(member.item_id),
                            role: member.role.clone(),
                            status: "ok",
                            item: None,
                        });
                        entries.push(json!({
                            "item": member_view,
                            "deduplicated": true,
                        }));
                    } else {
                        filtered_views.push(HandfulMemberView {
                            item_id: member.item_id.to_string(),
                            short_id: short_id(member.item_id),
                            role: member.role.clone(),
                            status: "unavailable",
                            item: None,
                        });
                        entries.push(json!({
                            "item": {
                                "id": member.item_id.to_string(),
                                "short_id": short_id(member.item_id),
                                "status": "unavailable",
                            },
                            "deduplicated": true,
                        }));
                    }
                }
                if let Some(ref mut view) = hf_view_opt {
                    let summary =
                        render_filtered_handful_summary(view.title.as_deref(), &filtered_views);
                    view.preview_text = preview_from_summary(&summary);
                    view.text = Some(summary);
                    view.truncated = false;
                }
            }
            let item_payload = match hf_view_opt {
                Some(view) => json!(view),
                None => json!({
                    "id": receipt.item_id.to_string(),
                    "short_id": short_id(receipt.item_id),
                    "kind": receipt.kind,
                    "byte_size": receipt.byte_size,
                }),
            };
            handful_json = Some(match manifest_opt {
                Some(manifest) => json!({
                    "item": item_payload,
                    "members": manifest.members,
                }),
                None => json!({
                    "item": item_payload,
                    "replayed": true,
                }),
            });
        } else {
            handful_json = Some(json!({
                "item": {
                    "id": receipt.item_id.to_string(),
                    "short_id": short_id(receipt.item_id),
                    "kind": receipt.kind,
                    "byte_size": receipt.byte_size,
                },
                "replayed": true,
            }));
        }
    }

    if entries.is_empty() {
        for (item_key, digest_hex) in replay_keys {
            match store.lookup_inbox_idempotency(&token.id, item_key, digest_hex)? {
                InboxIdempotencyLookup::Match(entry) => {
                    let visible = if can_read {
                        item_visible_under_policy(store, &policy, entry.item_id, cutoff)?
                    } else {
                        None
                    };
                    if let Some(item) = visible
                        && let Some(view) = build_item_views(
                            store,
                            &state.device_id,
                            std::slice::from_ref(&item),
                            Some(NOW_INLINE_TEXT_BYTES),
                            true,
                        )?
                        .into_iter()
                        .next()
                    {
                        entries.push(json!({
                            "item": view,
                            "deduplicated": true,
                        }));
                    } else {
                        entries.push(json!({
                            "item": {
                                "id": entry.item_id.to_string(),
                                "short_id": short_id(entry.item_id),
                                "kind": entry.kind,
                                "byte_size": entry.byte_size,
                            },
                            "deduplicated": true,
                        }));
                    }
                }
                InboxIdempotencyLookup::Miss | InboxIdempotencyLookup::Conflict => {
                    entries.push(json!({
                        "status": "unavailable",
                        "deduplicated": true,
                    }));
                }
            }
        }
    }

    Ok(PostWriteOutcome::Batch {
        entries,
        handful: handful_json,
        notify_ids: Vec::new(),
        first_id: Some(receipt.item_id),
        all_deduplicated: true,
        had_conflict: false,
    })
}
