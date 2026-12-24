//! Applying what other devices say happened to clips.
//!
//! Naming a file gives a peer nothing. A received clip is recorded as needing a file, and may pass
//! it on, only once that file's bytes arrived for that clip or the same content was captured here.

use rusqlite::{OptionalExtension, Transaction, params};
use shelf_core::{Clock, MergeOutcome, apply_sync_op};
use shelf_protocol::{ClipItem, DeviceId, Hlc, RepresentationMeta, SyncOp, SyncOpKind};

use crate::blobs::StagedFile;
use crate::db::{
    RemoteApplyOutcome, RemoteBatchOutcome, ShelfStore, insert_item_row, item_seq, read_item,
    record_item_hlc, update_item_row,
};
use crate::erase::{erase_in_tx, is_erased, remember_tombstone};
use crate::landing::{self, Landing};
use crate::schema::{ROLE_BLOB, ROLE_THUMB, add_ref, has_ref};
use crate::{BlobStore, StoreError};

/// How far after our own time a received clip may claim to have been used. More than two clocks that
/// are kept right differ by, and less than anyone would notice at the top of the list.
const TIME_ALLOWANCE_MS: u64 = 2 * 60 * 1_000;
/// How far ahead another device's logical clock may run. It never decides where a clip is shown, only
/// which of two edits is later, so this only has to keep nonsense out.
const MAX_CLOCK_LEAD_MS: u64 = 24 * 60 * 60 * 1_000;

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
        for (_, op) in ops {
            let by_ms = op.hlc.wall_ms.saturating_sub(now);
            if by_ms > MAX_CLOCK_LEAD_MS {
                return Err(StoreError::ClockAhead { by_ms });
            }
        }
        let mut outcome = RemoteBatchOutcome::default();
        let tx = self.conn.transaction()?;
        let mut landing = Landing::plan(&tx, arrived)?;
        for (seq, op) in ops {
            outcome.max_seq = outcome.max_seq.max(*seq);
            if apply_in_tx(&tx, op, now)? {
                outcome.applied += 1;
            } else {
                outcome.ignored += 1;
            }
        }
        for (_, op) in ops {
            if let SyncOpKind::InsertItem { item } = &op.kind
                && item.id == op.item_id
            {
                let missing = receive_content(&tx, &self.blobs, item, arrived)?;
                outcome
                    .still_missing
                    .extend(missing.into_iter().map(|rep| (op.item_id, rep)));
            }
        }
        landing.write(&tx)?;
        landing::commit(tx, landing)?;
        for (_, op) in ops {
            self.hlc = self.hlc.merge(now, &op.hlc);
        }
        // The ops are applied. What could not go yet stays queued, and every sync comes by here.
        drop(self.finish_erasing());
        Ok(outcome)
    }
}

/// Applies one operation. Returns whether anything here changed.
fn apply_in_tx(tx: &Transaction<'_>, op: &SyncOp, now_ms: u64) -> Result<bool, StoreError> {
    let id = op.item_id.to_string();
    let existing = read_item(tx, &id)?;
    if existing.as_ref().is_some_and(|item| item.is_local_only) || is_erased(tx, &id)? {
        return Ok(false);
    }
    let existing_hlc: Option<Hlc> = tx
        .query_row(
            "SELECT last_hlc_wall, last_hlc_counter, last_hlc_device
             FROM item_sync_state WHERE item_id = ?1",
            params![id],
            |r| {
                Ok(Hlc::new(
                    u64::try_from(r.get::<_, i64>(0)?).unwrap_or(0),
                    u16::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                    DeviceId::new(r.get::<_, String>(2)?),
                ))
            },
        )
        .optional()?;

    let changed = match apply_sync_op(existing.as_ref(), existing_hlc.as_ref(), op) {
        MergeOutcome::Ignored => return Ok(false),
        MergeOutcome::Erased => {
            let erased = erase_in_tx(tx, op.item_id, now_ms)?.is_some();
            if !erased {
                // The delete overtook the clip. Remember it, so the clip is refused when it comes.
                remember_tombstone(tx, &id, now_ms)?;
            }
            erased
        }
        MergeOutcome::Updated(mut next) => {
            let latest = now_ms.saturating_add(TIME_ALLOWANCE_MS);
            next.created_at_ms = next.created_at_ms.min(latest);
            next.updated_at_ms = next.updated_at_ms.min(latest);
            // The icon is not here until its bytes are.
            if let Some(app) = &mut next.source_app {
                app.icon_hash = None;
            }
            if existing.is_some() {
                update_item_row(tx, &next)?;
            } else {
                insert_item_row(tx, &next)?;
            }
            true
        }
    };
    if existing_hlc.is_none_or(|current| op.hlc > current) {
        record_item_hlc(tx, &id, &op.hlc)?;
    }
    Ok(changed)
}

/// Records which files of a received clip are among `arrived`, and returns the ones it still lacks.
fn receive_content(
    tx: &Transaction<'_>,
    blobs: &BlobStore,
    sent: &ClipItem,
    arrived: &[StagedFile],
) -> Result<Vec<RepresentationMeta>, StoreError> {
    let id = sent.id.to_string();
    let Some(item) = read_item(tx, &id)?.filter(|item| !item.is_local_only) else {
        return Ok(Vec::new());
    };
    let Some(seq) = item_seq(tx, &id)? else {
        return Ok(Vec::new());
    };
    let has_arrived = |hash, role| arrived.iter().any(|f| f.hash == hash && f.role == role);
    if let Some(thumb) = item.details.thumb_hash()
        && has_arrived(thumb, ROLE_THUMB)
    {
        add_ref(tx, seq, thumb, ROLE_THUMB)?;
    }
    if let Some(app) = &sent.source_app
        && let Some(icon) = app.icon_hash
        && has_arrived(icon, ROLE_THUMB)
    {
        tx.prepare_cached("UPDATE apps SET icon_hash = ?1 WHERE bundle_id = ?2")?
            .execute(params![icon.to_hex(), app.bundle_id])?;
    }
    let mut missing = Vec::new();
    for rep in item.representations {
        if has_arrived(rep.blob_hash, ROLE_BLOB) {
            add_ref(tx, seq, rep.blob_hash, ROLE_BLOB)?;
        } else if !has_ref(tx, seq, rep.blob_hash)? || !blobs.has_blob(rep.blob_hash) {
            missing.push(rep);
        }
    }
    Ok(missing)
}
