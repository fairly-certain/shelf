//! Warm `shelf.sock` query/mutation handling, policy projection, audit logging, and event fan-out.

use std::str::FromStr;

use shelf_cli::content::{NotReady, for_clipboard};
use shelf_cli::ipc::{
    EventBroadcaster, PushEvent, ReplayResult, SOCKET_ERR_FALLBACK_TOO_LARGE, ShelfNotifyEvent,
    SocketCopyPayload, SocketQuery, SocketRep, SocketReply,
};
use shelf_cli::ops::{ItemSummary, ListResult, PutResult, RepSummary, id_digits, is_latest};
use shelf_core::{AgentAction, AgentPolicy, Page, ParsedQuery, PrivacyPolicy, agent_source_app};
use shelf_protocol::{ClipItem, ContentKind, FileMeta, ImageMeta, ItemDetails, ItemId};
use shelf_store::{
    DurableEvent, EVENT_KIND_COPIED_OUT, IngestMeta, IngestOptions, IngestOutcome, IngestSourceApp,
    ItemReadStatus, RawRepresentation, ingest_clipboard_items_with_provenance,
};

use crate::time::parse_query_with_offset;

use super::capture::extract_raw_image;
use super::{Worker, WorkerCommand, WorkerEvent};

/// Digits shown for `short_id` in `shelf.sock` query replies (matches `shelf_cli::ops`).
const SHORT_ID_DIGITS: usize = 12;

impl Worker {
    pub(super) fn on_socket_event(&mut self, ev: ShelfNotifyEvent) {
        match ev {
            ShelfNotifyEvent::ToggleShelf {
                activation_token,
                pressed_at_ms,
            } => {
                self.out.send(WorkerEvent::ToggleRequested {
                    activation_token,
                    pressed_at_ms,
                });
                return;
            }
            ShelfNotifyEvent::ClipboardCopied { .. } => {
                return;
            }
            ShelfNotifyEvent::Trigger { .. } => {
                self.drain_and_broadcast_events();
                return;
            }
            ShelfNotifyEvent::EventsCleared { boot_epoch } => {
                if let Some(ref bc) = self.broadcaster {
                    bc.set_boot_epoch(boot_epoch);
                }
                self.last_broadcast_seq = self.store.latest_event_seq().unwrap_or(0);
                return;
            }
            ShelfNotifyEvent::ItemStored { item_id, .. } => {
                self.drain_and_broadcast_events();
                if let Ok(Some(item)) = self.store.get_item(item_id) {
                    self.maybe_wake_background_indexer_for_item(&item);
                }
                self.sync_soon();
            }
            ShelfNotifyEvent::SyncUpdated => {
                self.refresh_vector_index_if_changed();
                self.reconcile_sync();
                self.maybe_wake_background_indexer_for_pending_work();
                self.emit_status();
            }
            ShelfNotifyEvent::SenseUpdated => {
                self.refresh_vector_index_if_changed();
                self.emit_status();
            }
            ShelfNotifyEvent::MirrorConfigChanged => {
                if let Err(err) = self.store.reload_mirror_latest_dir() {
                    eprintln!("shelf-desktop: could not reload mirror_latest_dir ({err})");
                }
                return;
            }
            _ => {}
        }
        if self.rebuild_mem_index().is_err() {
            self.read_later(WorkerCommand::RebuildIndex);
        }
        self.out.send(WorkerEvent::StoreMutated);
    }

    pub(super) fn handle_socket_query(&mut self, query: SocketQuery) -> SocketReply {
        let err_reply = |message: String, code: i32| SocketReply::Err { message, code };
        let caller_agent = match &query {
            SocketQuery::Latest { agent, .. }
            | SocketQuery::List { agent, .. }
            | SocketQuery::Search { agent, .. }
            | SocketQuery::Find { agent, .. }
            | SocketQuery::Get { agent, .. }
            | SocketQuery::Put { agent, .. }
            | SocketQuery::Copy { agent, .. } => agent.as_deref().unwrap_or("cli"),
        };
        if let Err(msg) = self.store.check_agent_client_allowed(caller_agent) {
            return err_reply(msg, 4);
        }
        let policy = match self.store.load_agent_policy() {
            Ok(p) => p,
            Err(err) => return err_reply(err.to_string(), 1),
        };
        let read_denied = || err_reply("agents may not read clips (Shelf settings)".to_owned(), 4);
        let ok_json = |serialized: Result<String, serde_json::Error>| match serialized {
            Ok(payload_json) => SocketReply::Ok { payload_json },
            Err(err) => SocketReply::Err {
                message: err.to_string(),
                code: 1,
            },
        };
        match query {
            SocketQuery::Latest { kind, agent } => {
                if !policy.allow_read {
                    return read_denied();
                }
                let Some(item) = self.latest_allowed_item(&policy, kind) else {
                    return err_reply("no matching clips".to_owned(), 3);
                };
                self.record_socket_audit(
                    agent,
                    AgentAction::ReadLatest,
                    Some(item.id),
                    kind.map(ContentKind::as_str),
                );
                match self.item_summary(&item, false) {
                    Ok(summary) => ok_json(serde_json::to_string(&summary)),
                    Err(msg) => err_reply(msg, 1),
                }
            }
            SocketQuery::List {
                limit,
                offset,
                kind,
                agent,
            } => {
                if !policy.allow_read {
                    return read_denied();
                }
                let parsed = ParsedQuery {
                    kind,
                    ..Default::default()
                };
                let hit = self
                    .mem_index
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .search(&parsed, Some(&policy), limit, offset);
                let items = self.summaries_for_ids(&hit.ids, &policy);
                let found = format!("{} results", items.len());
                self.record_socket_audit(agent, AgentAction::List, None, Some(&found));
                ok_json(serde_json::to_string(&ListResult {
                    count: items.len(),
                    items,
                }))
            }
            SocketQuery::Search {
                text,
                limit,
                offset,
                agent,
            } => {
                if !policy.allow_read {
                    return read_denied();
                }
                let parsed = parse_query_with_offset(
                    &text,
                    self.clock.now_unix_ms(),
                    self.local_utc_offset_secs,
                );
                let hit = self
                    .mem_index
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .search(&parsed, Some(&policy), limit, offset);
                let items = self.summaries_for_ids(&hit.ids, &policy);
                let found = format!("{} results", items.len());
                self.record_socket_audit(agent, AgentAction::Search, None, Some(&found));
                ok_json(serde_json::to_string(&ListResult {
                    count: items.len(),
                    items,
                }))
            }
            SocketQuery::Find {
                text,
                limit,
                cursor,
                agent,
                all_history,
            } => {
                if !policy.allow_read {
                    return read_denied();
                }
                let now_ms = self.clock.now_unix_ms();
                let mut parsed = match self.store.parse_query(&text, self.clock.as_ref()) {
                    Ok(p) => p,
                    Err(err) => return err_reply(err.to_string(), 1),
                };
                if !all_history
                    && !parsed.saved_only
                    && parsed.after_ms.is_none()
                    && parsed.before_ms.is_none()
                {
                    parsed.recent_or_saved_after_ms = Some(now_ms.saturating_sub(86_400_000));
                }
                let decoded_cursor = match cursor.as_deref() {
                    Some(token) => match shelf_store::SearchCursor::decode(token) {
                        Some(c) => Some(c),
                        None => {
                            return err_reply(
                                "invalid pagination cursor; pass the exact next_cursor returned by the previous call"
                                    .to_owned(),
                                2,
                            );
                        }
                    },
                    None => None,
                };
                let clamped_limit = limit.clamp(1, 50);
                let page = match self.store.search_for_agent_after(
                    &parsed,
                    &policy,
                    clamped_limit,
                    decoded_cursor,
                ) {
                    Ok(p) => p,
                    Err(err) => return err_reply(err.to_string(), 1),
                };
                let items: Vec<ItemSummary> = page
                    .items
                    .iter()
                    .filter_map(|item| self.item_summary(item, false).ok())
                    .collect();
                let next_cursor = page.next.map(|c| c.encode());
                let has_more = next_cursor.is_some();
                let found = format!("{} results", items.len());
                self.record_socket_audit(agent, AgentAction::Search, None, Some(&found));
                ok_json(serde_json::to_string(&serde_json::json!({
                    "count": items.len(),
                    "items": items,
                    "has_more": has_more,
                    "next_cursor": next_cursor,
                })))
            }
            SocketQuery::Get { id, agent } => {
                if !policy.allow_read {
                    return read_denied();
                }
                let item = match self.store.project_item_for_policy(id, &policy, None) {
                    Ok(ItemReadStatus::Visible(item)) => *item,
                    Ok(ItemReadStatus::Denied) => {
                        return err_reply("that clip is hidden from agents".to_owned(), 4);
                    }
                    Ok(ItemReadStatus::Missing | ItemReadStatus::OutsideWindow) => {
                        return err_reply(format!("no clip {id}"), 3);
                    }
                    Err(err) => return err_reply(err.to_string(), 1),
                };
                self.record_socket_audit(agent, AgentAction::Get, Some(id), Some("meta"));
                match self.item_summary(&item, true) {
                    Ok(summary) => {
                        let Ok(mut val) = serde_json::to_value(&summary) else {
                            return err_reply("failed to serialise clip metadata".to_owned(), 1);
                        };
                        if let Ok((actor, provenance)) = self.store.item_provenance(id) {
                            if let Some(actor) = actor
                                && let Ok(v) = serde_json::to_value(&actor)
                            {
                                val["actor"] = v;
                            }
                            if let Some(prov) = provenance {
                                if let Some(sref) = &prov.source_ref {
                                    let verdict =
                                        shelf_cli::provenance::verify_source_ref(sref, None);
                                    val["staleness_verdict"] = serde_json::json!(verdict);
                                }
                                if let Ok(v) = serde_json::to_value(&prov) {
                                    val["provenance"] = v;
                                }
                            }
                        }
                        ok_json(serde_json::to_string(&val))
                    }
                    Err(msg) => err_reply(msg, 1),
                }
            }
            SocketQuery::Put {
                reps,
                title,
                save,
                copy,
                agent,
                actor,
                provenance: clip_provenance,
            } => {
                if !policy.allow_put {
                    return err_reply("agents may not add clips (Shelf settings)".to_owned(), 4);
                }
                if copy && !policy.allow_live_clipboard_write {
                    return err_reply(
                        "agents may not write the clipboard (Shelf settings)".to_owned(),
                        4,
                    );
                }
                let mut raw_reps = Vec::with_capacity(reps.len());
                for rep in reps {
                    match rep.into_raw() {
                        Ok((uti, bytes)) => raw_reps.push(RawRepresentation { uti, bytes }),
                        Err(err) => return err_reply(format!("bad base64: {err}"), 2),
                    }
                }
                let agent_name = agent.unwrap_or_else(|| "cli".to_owned());
                let provenance = agent_source_app(&agent_name);
                let source = IngestSourceApp {
                    bundle_id: provenance.bundle_id,
                    name: provenance.name,
                    accent_argb: provenance.accent_argb,
                    icon_png: None,
                };
                let pasteboard_items = [raw_reps];
                let ingest_options = IngestOptions {
                    title_override: title.clone(),
                    mark_saved: save,
                    force_local_only: false,
                    bypass_privacy_policy: true,
                    defer_thumbnail: true,
                };
                let outcome = match ingest_clipboard_items_with_provenance(
                    &mut self.store,
                    &pasteboard_items,
                    Some(&source),
                    &PrivacyPolicy::default(),
                    &self.device_id,
                    self.clock.as_ref(),
                    &IngestMeta {
                        options: &ingest_options,
                        actor: actor.as_deref(),
                        provenance: clip_provenance.as_deref(),
                    },
                ) {
                    Ok(outcome) => outcome,
                    Err(err) => return err_reply(err.to_string(), 1),
                };
                let IngestOutcome::Stored {
                    item, deduplicated, ..
                } = outcome
                else {
                    return err_reply(
                        "that content is marked private, so it was not stored".to_owned(),
                        2,
                    );
                };
                if !deduplicated {
                    self.maybe_wake_background_indexer_for_item(&item);
                } else if item.kind == ContentKind::Image {
                    self.maybe_wake_background_indexer_for_pending_work();
                }
                self.upsert_mem_index(&item, None);
                if matches!(
                    &item.details,
                    ItemDetails::Image(ImageMeta {
                        thumb_hash: None,
                        ..
                    })
                ) && let Some(raw_image) = extract_raw_image(&pasteboard_items)
                {
                    drop(self.inbox.send(WorkerCommand::MakeThumbnail {
                        id: item.id,
                        raw_image,
                    }));
                }
                self.sync_soon();
                self.out.send(WorkerEvent::ClipCaptured {
                    id: item.id,
                    created_at_ms: item.created_at_ms,
                });
                self.out.send(WorkerEvent::StoreMutated);
                self.drain_and_broadcast_events();
                self.record_socket_audit(
                    Some(agent_name),
                    AgentAction::Put,
                    Some(item.id),
                    Some(if copy { "copy=true" } else { "copy=false" }),
                );
                let mut summary = match self.item_summary(&item, false) {
                    Ok(s) => s,
                    Err(msg) => return err_reply(msg, 1),
                };
                let first_source_app = summary.source_app.replace(source.name).filter(|_| {
                    summary.source_bundle_id.as_deref() != Some(source.bundle_id.as_str())
                });
                summary.source_bundle_id = Some(source.bundle_id);
                if title.is_some() {
                    summary.title = title;
                }
                let result = PutResult {
                    item: summary,
                    deduplicated,
                    first_source_app,
                    copied_to_clipboard: false,
                    copy_error: None,
                    listener_notified: true,
                };
                ok_json(serde_json::to_string(&result))
            }
            SocketQuery::Copy {
                target,
                plain_only,
                agent,
                max_bytes,
            } => {
                if !policy.allow_read || !policy.allow_live_clipboard_write {
                    return err_reply(
                        "agents may not write the clipboard (Shelf settings)".to_owned(),
                        4,
                    );
                }
                if is_latest(&target) {
                    return err_reply(
                        "copy rejects 'latest'; pass an explicit clip ID from shelf find/list or put"
                            .to_owned(),
                        2,
                    );
                }
                let item = {
                    let trimmed = target.trim();
                    let Some(digits) = id_digits(trimmed) else {
                        return err_reply(
                            format!(
                                "{trimmed} is not a clip ID; use one from shelf find/list, at least its first 6 characters"
                            ),
                            2,
                        );
                    };
                    let id = if let Ok(id) = ItemId::from_str(&digits) {
                        id
                    } else {
                        let found = match self.store.ids_starting_with(&digits, 5) {
                            Ok(ids) => ids,
                            Err(err) => return err_reply(err.to_string(), 1),
                        };
                        match found.as_slice() {
                            [] => return err_reply(format!("no clip {trimmed}"), 3),
                            [id] => *id,
                            several => {
                                let ids: Vec<String> =
                                    several.iter().map(ToString::to_string).collect();
                                return err_reply(
                                    format!(
                                        "{trimmed} matches more than one clip: {}",
                                        ids.join(", ")
                                    ),
                                    2,
                                );
                            }
                        }
                    };
                    match self.store.project_item_for_policy(id, &policy, None) {
                        Ok(ItemReadStatus::Visible(item)) => *item,
                        Ok(ItemReadStatus::Denied) => {
                            return err_reply("that clip is hidden from agents".to_owned(), 4);
                        }
                        Ok(ItemReadStatus::Missing | ItemReadStatus::OutsideWindow) => {
                            return err_reply(format!("no clip {id}"), 3);
                        }
                        Err(err) => return err_reply(err.to_string(), 1),
                    }
                };
                let raw_items = match for_clipboard(&self.store, &item, plain_only) {
                    Ok(items) => items,
                    Err(NotReady::NotHere) => {
                        return err_reply(
                            format!(
                                "that clip's content is not on this device; `shelf sync fetch {}` asks the others for it",
                                item.id
                            ),
                            3,
                        );
                    }
                    Err(NotReady::NoPlainText) => {
                        return err_reply(format!("clip {} has no plain text", item.id), 3);
                    }
                    Err(NotReady::Store(err)) => return err_reply(err.to_string(), 1),
                };
                let total_bytes = raw_items
                    .iter()
                    .flat_map(|pb_item| pb_item.iter())
                    .map(|rep| rep.bytes.len())
                    .fold(0usize, usize::saturating_add);
                if total_bytes > max_bytes {
                    return err_reply(
                        "payload too large for socket".to_owned(),
                        i32::from(SOCKET_ERR_FALLBACK_TOO_LARGE),
                    );
                }
                let items: Vec<Vec<SocketRep>> = raw_items
                    .into_iter()
                    .map(|pb_item| {
                        pb_item
                            .into_iter()
                            .map(|rep| SocketRep::from_raw(rep.uti, &rep.bytes))
                            .collect()
                    })
                    .collect();
                let actor_copy = agent.clone();
                if self
                    .store
                    .record_kind_event(
                        self.clock.now_unix_ms(),
                        Some(item.id),
                        EVENT_KIND_COPIED_OUT,
                        Some("agent"),
                        actor_copy.as_deref(),
                    )
                    .is_ok()
                {
                    self.drain_and_broadcast_events();
                }
                self.record_socket_audit(
                    agent,
                    AgentAction::CopyToClipboard,
                    Some(item.id),
                    Some(if plain_only { "plain" } else { "rich" }),
                );
                let payload = SocketCopyPayload {
                    item_id: item.id.to_string(),
                    plain_only,
                    items,
                };
                ok_json(serde_json::to_string(&payload))
            }
        }
    }

    fn record_socket_audit(
        &self,
        agent: Option<String>,
        action: AgentAction,
        id: Option<ItemId>,
        detail: Option<&str>,
    ) {
        let name = agent.unwrap_or_else(|| "cli".to_owned());
        drop(
            self.store
                .record_agent_audit(&name, action, id, detail, self.clock.as_ref()),
        );
    }

    fn latest_allowed_item(
        &self,
        policy: &AgentPolicy,
        kind: Option<ContentKind>,
    ) -> Option<ClipItem> {
        let parsed = ParsedQuery {
            kind,
            ..Default::default()
        };
        let mut offset = 0;
        let batch = 16;
        loop {
            let hit = self
                .mem_index
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .search(&parsed, Some(policy), batch, offset);
            if hit.ids.is_empty() {
                return None;
            }
            for &id in &hit.ids {
                if let Ok(Some(item)) = self.store.get_item(id)
                    && item.deleted_at_ms.is_none()
                    && policy.can_read_item(
                        item.is_local_only,
                        item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
                    )
                {
                    return Some(item);
                }
            }
            if hit.ids.len() < batch {
                return None;
            }
            offset += hit.ids.len();
        }
    }

    fn summaries_for_ids(&self, ids: &[ItemId], policy: &AgentPolicy) -> Vec<ItemSummary> {
        ids.iter()
            .filter_map(|&id| {
                let item = self.store.get_item(id).ok()??;
                if item.deleted_at_ms.is_some()
                    || !policy.can_read_item(
                        item.is_local_only,
                        item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
                    )
                {
                    return None;
                }
                self.item_summary(&item, false).ok()
            })
            .collect()
    }

    fn item_summary(&self, item: &ClipItem, include_url: bool) -> Result<ItemSummary, String> {
        let mut details = serde_json::to_value(&item.details).map_err(|e| e.to_string())?;
        if let ItemDetails::Image(ImageMeta {
            thumb_hash: Some(hash),
            ..
        })
        | ItemDetails::File(FileMeta {
            thumb_hash: Some(hash),
            ..
        }) = &item.details
        {
            details["thumb_hash"] = hash.to_hex().into();
        }
        let full = item.id.to_string();
        let mut short = full.replace('-', "");
        short.truncate(SHORT_ID_DIGITS);
        let short_id = if self
            .store
            .ids_ever_starting_with(&short, 2)
            .is_ok_and(|matches| matches.len() > 1)
        {
            full.clone()
        } else {
            short
        };
        Ok(ItemSummary {
            id: full,
            short_id,
            kind: item.kind,
            created_at_ms: item.created_at_ms,
            updated_at_ms: item.updated_at_ms,
            title: item.title.clone(),
            preview_text: item.preview_text.clone(),
            source_app: item.source_app.as_ref().map(|a| a.name.clone()),
            source_bundle_id: item.source_app.as_ref().map(|a| a.bundle_id.clone()),
            site: item
                .source_url
                .as_deref()
                .and_then(Page::parse)
                .map(|page| page.site().to_owned()),
            source_url: include_url.then(|| item.source_url.clone()).flatten(),
            is_saved: item.is_saved,
            details,
            representations: item
                .representations
                .iter()
                .map(|r| RepSummary {
                    uti: r.uti.clone(),
                    mime: r.mime.clone(),
                    byte_size: r.byte_size,
                })
                .collect(),
        })
    }

    pub(super) fn drain_and_broadcast_events(&mut self) {
        let Some(ref bc) = self.broadcaster else {
            return;
        };
        let boot_epoch = bc.boot_epoch();
        loop {
            let Ok(rows) = self.store.events_after(self.last_broadcast_seq, 128) else {
                break;
            };
            if rows.is_empty() {
                break;
            }
            for ev in rows {
                self.last_broadcast_seq = ev.seq;
                let app_name = ev.source.clone();
                bc.broadcast(PushEvent {
                    seq: ev.seq,
                    boot_epoch,
                    event_id: ev.event_id,
                    kind: ev.kind,
                    item_id: ev.item_id,
                    source: ev.source,
                    device: Some(ev.device_id),
                    actor_name: ev.actor_name,
                    app_name,
                    detail: ev.detail,
                    at_ms: ev.at_ms,
                });
            }
        }
    }

    pub(super) fn check_subscribe_auth(&self, agent: Option<&str>) -> Result<(), String> {
        let caller = agent.unwrap_or("cli");
        self.store.check_agent_client_allowed(caller)?;
        let policy = self
            .store
            .load_agent_policy()
            .map_err(|err| err.to_string())?;
        if !policy.allow_read {
            return Err("agents may not read clips (Shelf settings)".to_owned());
        }
        Ok(())
    }

    pub(super) fn replay_events(&self, after_seq: i64, limit: usize) -> ReplayResult {
        let boot_epoch = self
            .broadcaster
            .as_ref()
            .map_or_else(|| self.store.boot_epoch(), EventBroadcaster::boot_epoch);
        let purged_before = self.store.purged_before_seq().unwrap_or(0);
        if after_seq > 0 && purged_before > 0 && after_seq < purged_before {
            let earliest = self
                .store
                .earliest_event_seq()
                .ok()
                .flatten()
                .unwrap_or_else(|| self.store.latest_event_seq().unwrap_or(0));
            return ReplayResult::Lagged {
                earliest_seq: earliest,
            };
        }
        let rows = self
            .store
            .events_after(after_seq, limit)
            .unwrap_or_default();
        ReplayResult::Events(
            rows.into_iter()
                .map(|ev: DurableEvent| {
                    let app_name = ev.source.clone();
                    PushEvent {
                        seq: ev.seq,
                        boot_epoch,
                        event_id: ev.event_id,
                        kind: ev.kind,
                        item_id: ev.item_id,
                        source: ev.source,
                        device: Some(ev.device_id),
                        actor_name: ev.actor_name,
                        app_name,
                        detail: ev.detail,
                        at_ms: ev.at_ms,
                    }
                })
                .collect(),
        )
    }
}
