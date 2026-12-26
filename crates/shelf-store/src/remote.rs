//! Applying what other devices say happened to clips.
//!
//! Naming a file gives a peer nothing. A received clip is recorded as needing a file, and may pass
//! it on, only once that file's bytes arrived for that clip or the same content was captured here.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use shelf_core::{Clock, Marks};
use shelf_protocol::{ClipItem, DeviceId, Hlc, RepresentationMeta, SyncOp, SyncOpKind};

use crate::address::{SOURCE_URL_UTI, digest_without_address};
use crate::blobs::StagedFile;
use crate::db::{
    RemoteApplyOutcome, RemoteBatchOutcome, ShelfStore, insert_item_row, item_seq, read_item,
    record_occurrence_in_tx, set_used, to_i64,
};
use crate::erase::{erase_in_tx, is_erased, remember_tombstone};
use crate::events::{EVENT_KIND_ERASED, EVENT_KIND_STORED, record_event_in_tx};
use crate::landing::{self, Landing};
use crate::mirror::RemoteMirrorBatch;
use crate::schema::{ROLE_BLOB, ROLE_THUMB, add_refs, has_ref};
use crate::transfer::LEGACY_ORIGIN;
use crate::{BlobStore, StoreError};

/// Maximum batch size for emitting durable `clip_events` during remote sync catch-up.
/// Live sync batches stay well within this bound; bulk initial-sync imports skip per-row events.
const MAX_REMOTE_EVENT_BATCH: usize = 32;

impl ShelfStore {
    /// [`Self::apply_remote_sync_ops_batch`] for one operation that brought no content.
    pub fn apply_remote_sync_op(
        &mut self,
        op: &SyncOp,
        clock: &dyn Clock,
    ) -> Result<RemoteApplyOutcome, StoreError> {
        let outcome = self.apply_remote_sync_ops_batch(&[(0, op.clone())], &[], clock)?;
        Ok(if outcome.applied > 0 {
            RemoteApplyOutcome::Applied
        } else {
            RemoteApplyOutcome::Ignored
        })
    }

    /// Reconciles a batch of remote `(seq, SyncOp)` pairs, and stores the content in `arrived` that
    /// the clips they add refer to, in one transaction. Nothing is echoed into this device's own
    /// journal.
    ///
    /// Content is matched against every clip the batch names, not only the ones it changes, so
    /// replaying a batch repairs a clip whose content never made it to disk.
    pub fn apply_remote_sync_ops_batch(
        &mut self,
        ops: &[(i64, SyncOp)],
        arrived: &[StagedFile],
        clock: &dyn Clock,
    ) -> Result<RemoteBatchOutcome, StoreError> {
        let now = clock.now_unix_ms();
        let emit_events = ops.len() <= MAX_REMOTE_EVENT_BATCH;
        let mut outcome = RemoteBatchOutcome::default();
        let mut mirror_batch = self
            .mirror_latest_dir
            .is_some()
            .then(RemoteMirrorBatch::default);
        let tx = self.begin_erase()?;
        let mut landing = Landing::plan(&tx, arrived)?;
        for (seq, op) in ops {
            outcome.max_seq = outcome.max_seq.max(*seq);
            if apply_in_tx(
                &tx,
                &self.device_id,
                op,
                now,
                emit_events,
                mirror_batch.as_mut(),
            )? {
                outcome.applied += 1;
            } else {
                outcome.ignored += 1;
            }
        }
        for (_, op) in ops {
            if let SyncOpKind::InsertItem { item } = &op.kind
                && item.id == op.item_id
            {
                let missing = receive_content(&tx, &self.blobs, item, &landing)?;
                outcome
                    .still_missing
                    .extend(missing.into_iter().map(|rep| (op.item_id, rep)));
            }
        }
        landing.write(&tx, &self.blobs)?;
        landing::commit(tx, landing)?;
        if let Some(batch) = mirror_batch.as_ref() {
            self.mirror_after_remote_batch(batch);
        }
        // The ops are applied. What could not go yet stays queued, and every sync comes by here.
        drop(self.finish_erasing());
        Ok(outcome)
    }
}

/// Applies one operation. Returns whether anything shown here changed.
fn apply_in_tx(
    tx: &Transaction<'_>,
    own_device: &DeviceId,
    op: &SyncOp,
    now_ms: u64,
    emit_events: bool,
    mut mirror_batch: Option<&mut RemoteMirrorBatch>,
) -> Result<bool, StoreError> {
    if op.hlc.device_id == *own_device {
        return Ok(false);
    }
    let id = op.item_id.to_string();
    let row: Option<(i64, bool, bool, u64, Option<String>)> = tx
        .prepare_cached(
            "SELECT seq, is_local_only, is_saved, max(updated_at_ms, 0), title
             FROM items WHERE id = ?1",
        )?
        .query_row(params![id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get::<_, Option<String>>(4).ok().flatten(),
            ))
        })
        .optional()?;
    if row
        .as_ref()
        .is_some_and(|(_, is_local_only, ..)| *is_local_only)
    {
        return Ok(false);
    }
    let erased_already = is_erased(tx, &id)?;
    if erased_already {
        if matches!(&op.kind, SyncOpKind::TombstoneItem { .. }) {
            relay_sync_op(tx, op, now_ms)?;
        }
        return Ok(false);
    }
    match &op.kind {
        SyncOpKind::TombstoneItem { .. } => {
            let erased = erase_in_tx(tx, op.item_id, now_ms)?.is_some();
            if erased && emit_events {
                record_event_in_tx(
                    tx,
                    now_ms,
                    Some(&id),
                    EVENT_KIND_ERASED,
                    None,
                    None,
                    Some("remote_sync"),
                )?;
            } else if !erased {
                // The delete overtook the clip. Remember it, so the clip is refused when it comes.
                tx.prepare_cached("DELETE FROM item_sync_state WHERE item_id = ?1")?
                    .execute(params![id])?;
                tx.prepare_cached(
                    "DELETE FROM sync_ops WHERE item_id = ?1 AND op_kind <> 'tombstone_item'",
                )?
                .execute(params![id])?;
                remember_tombstone(tx, &id, now_ms)?;
            }
            relay_sync_op(tx, op, now_ms)?;
            if erased && let Some(batch) = mirror_batch.as_deref_mut() {
                batch.erased.push(op.item_id);
            }
            return Ok(erased);
        }
        // What was captured here is already here.
        SyncOpKind::InsertItem { item }
            if item.is_local_only
                || item.id != op.item_id
                || item.origin_device == *own_device
                || (item.origin_device.as_str() == LEGACY_ORIGIN
                    && op.hlc.device_id == *own_device) =>
        {
            return Ok(false);
        }
        _ => {}
    }

    let mut marks = heard_so_far(tx, &id)?.unwrap_or_default();
    if let Some((_, _, is_saved, used_ms, ref title)) = row {
        marks.is_saved = is_saved;
        marks.used_ms = used_ms;
        if !marks.title_set {
            marks.title.clone_from(title);
        }
    }
    let was_saved_at = marks.saved_at.clone();
    let was_title_at = marks.title_at.clone();
    let was_used_ms = marks.used_ms;
    let changed = marks.apply(op, now_ms);
    let saved_changed = marks.saved_at != was_saved_at;
    let title_changed = marks.title_at != was_title_at;
    let used_changed = marks.used_ms != was_used_ms;
    if changed {
        tx.prepare_cached(
            "INSERT OR REPLACE INTO item_sync_state (
                 item_id, last_hlc_wall, last_hlc_counter, last_hlc_device,
                 early_saved, early_used_ms,
                 title_hlc_wall, title_hlc_counter, title_hlc_device,
                 early_title, early_title_set
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?
        .execute(params![
            id,
            to_i64(marks.saved_at.wall_ms),
            marks.saved_at.counter,
            marks.saved_at.device_id.as_str(),
            marks.is_saved,
            to_i64(marks.used_ms),
            to_i64(marks.title_at.wall_ms),
            marks.title_at.counter,
            marks.title_at.device_id.as_str(),
            marks.title.as_deref(),
            marks.title_set,
        ])?;
    }
    let applied = match (row, &op.kind) {
        (Some((seq, ..)), kind) => {
            if saved_changed {
                tx.prepare_cached("UPDATE items SET is_saved = ?1 WHERE seq = ?2")?
                    .execute(params![marks.is_saved, seq])?;
            }
            if title_changed {
                tx.prepare_cached("UPDATE items SET title = ?1 WHERE seq = ?2")?
                    .execute(params![marks.title.as_deref(), seq])?;
            }
            if used_changed {
                set_used(tx, seq, to_i64(marks.used_ms))?;
                if emit_events {
                    match kind {
                        SyncOpKind::InsertItem { item } => {
                            record_event_in_tx(
                                tx,
                                marks.used_ms,
                                Some(&id),
                                EVENT_KIND_STORED,
                                None,
                                item.source_app.as_ref().map(|a| a.name.as_str()),
                                Some("remote_sync"),
                            )?;
                        }
                        SyncOpKind::Used { .. } => {
                            let source_name: Option<String> = tx
                                .prepare_cached("SELECT source_name FROM items WHERE seq = ?1")?
                                .query_row(params![seq], |r| r.get(0))
                                .optional()?
                                .flatten();
                            record_event_in_tx(
                                tx,
                                marks.used_ms,
                                Some(&id),
                                EVENT_KIND_STORED,
                                None,
                                source_name.as_deref(),
                                Some("remote_sync"),
                            )?;
                        }
                        _ => {}
                    }
                }
            }
            let mut thumb_backfilled = false;
            if let SyncOpKind::InsertItem { item: sent } = kind
                && let shelf_protocol::ItemDetails::Image(sent_img) = &sent.details
                && let Some(thumb_hash) = sent_img.thumb_hash
            {
                let existing: Option<(String, Option<String>, String)> = tx
                    .prepare_cached(
                        "SELECT details_json, title, preview_text FROM items WHERE seq = ?1",
                    )?
                    .query_row(params![seq], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .optional()?;
                if let Some((details_json, mut title, mut preview_text)) = existing
                    && let Ok(mut details) =
                        serde_json::from_str::<shelf_protocol::ItemDetails>(&details_json)
                    && let shelf_protocol::ItemDetails::Image(local_img) = &mut details
                    && local_img.thumb_hash.is_none()
                {
                    local_img.thumb_hash = Some(thumb_hash);
                    if local_img.width == 0 && sent_img.width > 0 {
                        local_img.width = sent_img.width;
                    }
                    if local_img.height == 0 && sent_img.height > 0 {
                        local_img.height = sent_img.height;
                    }
                    if title.is_none() || title.as_deref() == Some(preview_text.as_str()) {
                        title = sent.title.clone().or(title);
                    }
                    if !sent.preview_text.is_empty() {
                        preview_text.clone_from(&sent.preview_text);
                    }
                    tx.prepare_cached(
                        "UPDATE items SET details_json = ?1, title = ?2, preview_text = ?3 WHERE seq = ?4",
                    )?
                    .execute(params![
                        serde_json::to_string(&details)?,
                        title,
                        preview_text,
                        seq
                    ])?;
                    thumb_backfilled = true;
                }
            }
            changed || thumb_backfilled
        }
        (None, SyncOpKind::InsertItem { item }) => {
            let mut item = ClipItem::clone(item);
            item.kind = item.details.kind();
            item.is_saved = marks.is_saved;
            item.title = marks.title_or(item.title);
            item.updated_at_ms = marks.used_ms;
            item.created_at_ms = item.created_at_ms.min(marks.used_ms);
            item.deleted_at_ms = None;
            // Every machine used to go by the same name, so say which one this was.
            if item.origin_device.as_str() == LEGACY_ORIGIN {
                item.origin_device = op.hlc.device_id.clone();
            }
            // The icon is not here until its bytes are.
            if let Some(app) = &mut item.source_app {
                app.icon_hash = None;
            }
            // As in this device's own history, so that the same words copied here are the same clip.
            let formats = &mut item.representations;
            if let Some(digest) = digest_without_address(item.content_hash, formats) {
                item.content_hash = digest;
                formats.retain(|rep| rep.uti != SOURCE_URL_UTI);
            }
            let seq = insert_item_row(tx, &item, true)?;
            let peer_actor = shelf_protocol::ActorMeta {
                kind: if item.source_app.as_ref().is_some_and(|a| {
                    a.bundle_id.len() >= 6 && a.bundle_id[..6].eq_ignore_ascii_case("agent.")
                }) {
                    shelf_protocol::ActorKind::Agent
                } else {
                    shelf_protocol::ActorKind::Human
                },
                attestation: shelf_protocol::ActorAttestation::PeerAsserted,
                name: item.source_app.as_ref().map(|a| a.name.clone()),
                bundle_id: item.source_app.as_ref().map(|a| a.bundle_id.clone()),
            };
            tx.prepare_cached(
                "UPDATE items
                 SET actor_kind = ?1, actor_attestation = ?2, actor_name = ?3
                 WHERE seq = ?4",
            )?
            .execute(params![
                peer_actor.kind.as_str(),
                peer_actor.attestation.as_str(),
                peer_actor.name.as_deref(),
                seq,
            ])?;
            record_occurrence_in_tx(
                tx,
                seq,
                item.id,
                item.updated_at_ms,
                &item.origin_device,
                &peer_actor,
                None,
            )?;
            if emit_events {
                record_event_in_tx(
                    tx,
                    item.updated_at_ms,
                    Some(&id),
                    EVENT_KIND_STORED,
                    None,
                    item.source_app.as_ref().map(|a| a.name.as_str()),
                    Some("remote_sync"),
                )?;
            }
            true
        }
        // Kept until the clip itself arrives.
        (None, _) => false,
    };
    relay_sync_op(tx, op, now_ms)?;
    if applied
        && matches!(
            &op.kind,
            SyncOpKind::InsertItem { .. } | SyncOpKind::Used { .. }
        )
        && let Some(batch) = mirror_batch
    {
        batch.touched.push(op.item_id);
    }
    Ok(applied)
}

/// Inserts a valid remote non-local-only op into `sync_ops` preserving its original `op_id` and
/// `hlc_device` so 3-device chains (`A <-> B <-> C`) relay without echoing back to the author.
///
/// Relayed `InsertItem` ops store compact `relay_item` rows with an empty payload (hydrated from
/// `items` on egress), avoiding duplicating 23k+ clip JSON blobs in `history.sqlite`.
fn relay_sync_op(tx: &Transaction<'_>, op: &SyncOp, now_ms: u64) -> Result<(), StoreError> {
    if op.hlc.wall_ms > shelf_core::merge::LAST_WALL_MS {
        return Ok(());
    }
    let (op_kind, payload_json) = match &op.kind {
        SyncOpKind::InsertItem { item } => {
            if item.is_local_only {
                return Ok(());
            }
            ("relay_item", String::new())
        }
        SyncOpKind::TombstoneItem { .. } => ("tombstone_item", serde_json::to_string(op)?),
        SyncOpKind::SetSaved { .. } => ("set_saved", serde_json::to_string(op)?),
        SyncOpKind::SetTitle { .. } => ("set_title", serde_json::to_string(op)?),
        SyncOpKind::Used { .. } => ("used", serde_json::to_string(op)?),
    };
    tx.prepare_cached(
        "INSERT OR IGNORE INTO sync_ops (
             op_id, hlc_wall_ms, hlc_counter, hlc_device,
             item_id, op_kind, payload_json, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?
    .execute(params![
        op.op_id.to_string(),
        to_i64(op.hlc.wall_ms),
        op.hlc.counter,
        op.hlc.device_id.as_str(),
        op.item_id.to_string(),
        op_kind,
        payload_json,
        to_i64(now_ms),
    ])?;
    Ok(())
}

/// What was said about a clip so far. The clip's own row counts for more once there is one, except
/// for which edits decided the star and title.
pub(crate) fn heard_so_far(conn: &Connection, id: &str) -> Result<Option<Marks>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT last_hlc_wall, last_hlc_counter, last_hlc_device, early_saved, early_used_ms,
                    title_hlc_wall, title_hlc_counter, title_hlc_device, early_title, early_title_set
             FROM item_sync_state WHERE item_id = ?1",
        )?
        .query_row(params![id], |r| {
            Ok(Marks {
                saved_at: Hlc::new(r.get(0)?, r.get(1)?, DeviceId::new(r.get::<_, String>(2)?)),
                is_saved: r.get(3)?,
                used_ms: r.get(4)?,
                title_at: Hlc::new(r.get(5)?, r.get(6)?, DeviceId::new(r.get::<_, String>(7)?)),
                title: r.get(8)?,
                title_set: r.get(9)?,
            })
        })
        .optional()?)
}

/// Records which files of a received clip came with it, and returns the ones it still lacks.
fn receive_content(
    tx: &Transaction<'_>,
    blobs: &BlobStore,
    sent: &ClipItem,
    landing: &Landing<'_>,
) -> Result<Vec<RepresentationMeta>, StoreError> {
    let id = sent.id.to_string();
    let Some(item) = read_item(tx, &id)?.filter(|item| !item.is_local_only) else {
        return Ok(Vec::new());
    };
    let Some(seq) = item_seq(tx, &id)? else {
        return Ok(Vec::new());
    };
    let has_arrived = |hash, role| landing.brings(hash, role);
    let details = Some(&item.details);
    add_refs(tx, seq, &item.representations, details, has_arrived)?;
    if let Some(app) = &sent.source_app
        && let Some(icon) = app.icon_hash
        && has_arrived(icon, ROLE_THUMB)
    {
        tx.prepare_cached(
            "UPDATE apps SET icon_hash = ?1 WHERE bundle_id = ?2 AND icon_hash IS NULL",
        )?
        .execute(params![icon.to_hex(), app.bundle_id])?;
    }
    let mut missing = Vec::new();
    for rep in item.representations {
        let is_stored = if has_ref(tx, seq, rep.blob_hash, ROLE_BLOB)? {
            blobs.has_blob(rep.blob_hash)
                || tx
                    .prepare_cached("SELECT EXISTS(SELECT 1 FROM inline_blobs WHERE hash = ?1)")?
                    .query_row(params![rep.blob_hash.0], |r| r.get::<_, bool>(0))?
        } else {
            false
        };
        if rep.uti != SOURCE_URL_UTI && !has_arrived(rep.blob_hash, ROLE_BLOB) && !is_stored {
            missing.push(rep);
        }
    }
    Ok(missing)
}
