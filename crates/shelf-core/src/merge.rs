//! Deterministic CRDT / HLC op-log reconciliation for future Phase 6 peer-to-peer sync.

use shelf_protocol::{ClipItem, Hlc, SyncOp, SyncOpKind};

/// Result of applying a remote or local [`SyncOp`] to an optional current item state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    /// Item was inserted or updated with the resulting state.
    Updated(Box<ClipItem>),
    /// Item must be erased for good. Any device's delete is final, so this holds whatever else has
    /// happened to the clip and in whatever order.
    Erased,
    /// Operation was older than or superseded by current state (no-op).
    Ignored,
}

/// Applies a [`SyncOp`] deterministically: a tombstone always erases, and anything else is
/// last-writer-wins by HLC. The store remembers erased IDs, so it never offers a clip that is gone.
///
/// Starring and titling leave `updated_at_ms` alone: it means "last used" and decides the order.
#[must_use]
pub fn apply_sync_op(
    current: Option<&ClipItem>,
    current_hlc: Option<&Hlc>,
    op: &SyncOp,
) -> MergeOutcome {
    let is_delete = matches!(op.kind, SyncOpKind::TombstoneItem { .. });
    if !is_delete && current_hlc.is_some_and(|existing| &op.hlc <= existing) {
        return MergeOutcome::Ignored;
    }

    match &op.kind {
        SyncOpKind::InsertItem { item } => {
            if item.is_local_only || item.id != op.item_id {
                return MergeOutcome::Ignored;
            }
            let mut next = item.clone();
            // Hidden here and waiting for undo to run out: news from elsewhere must not show it.
            next.deleted_at_ms = current.and_then(|existing| existing.deleted_at_ms);
            MergeOutcome::Updated(next)
        }
        SyncOpKind::TombstoneItem { .. } => MergeOutcome::Erased,
        SyncOpKind::SetSaved { is_saved } => {
            let Some(existing) = current else {
                return MergeOutcome::Ignored;
            };
            let mut next = existing.clone();
            next.is_saved = *is_saved;
            MergeOutcome::Updated(Box::new(next))
        }
        SyncOpKind::SetTitle { title } => {
            let Some(existing) = current else {
                return MergeOutcome::Ignored;
            };
            let mut next = existing.clone();
            next.title.clone_from(title);
            MergeOutcome::Updated(Box::new(next))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_protocol::{ContentHash, ContentKind, DeviceId, ItemDetails, ItemId, TextMeta};

    fn sample_item(id: ItemId, updated_at_ms: u64) -> ClipItem {
        ClipItem {
            id,
            created_at_ms: updated_at_ms,
            updated_at_ms,
            origin_device: DeviceId::new("mac-1"),
            kind: ContentKind::Text,
            details: ItemDetails::Text(TextMeta {
                char_count: 5,
                word_count: 1,
                line_count: 1,
                token_hint: None,
            }),
            title: None,
            preview_text: "hello".into(),
            search_text: "hello".into(),
            content_hash: ContentHash([7u8; 32]),
            source_app: None,
            source_url: None,
            representations: Vec::new(),
            is_saved: false,
            is_local_only: false,
            deleted_at_ms: None,
        }
    }

    #[test]
    fn newer_hlc_updates_and_stale_hlc_is_ignored() {
        let id = ItemId::from_unix_ms(1000, [1; 10]);
        let item = sample_item(id, 1000);
        let hlc_new = Hlc::new(2000, 0, DeviceId::new("linux-1"));
        let hlc_old = Hlc::new(1500, 0, DeviceId::new("ios-1"));

        let save_op = SyncOp {
            op_id: ItemId::from_unix_ms(2000, [2; 10]),
            hlc: hlc_new.clone(),
            item_id: id,
            kind: SyncOpKind::SetSaved { is_saved: true },
        };
        let MergeOutcome::Updated(saved) = apply_sync_op(Some(&item), Some(&hlc_old), &save_op)
        else {
            panic!("expected updated item");
        };
        assert!(saved.is_saved);

        let stale_op = SyncOp {
            op_id: ItemId::from_unix_ms(1500, [3; 10]),
            hlc: hlc_old,
            item_id: id,
            kind: SyncOpKind::SetSaved { is_saved: false },
        };
        assert_eq!(
            apply_sync_op(Some(&saved), Some(&hlc_new), &stale_op),
            MergeOutcome::Ignored
        );

        // A delete made before the star still wins, so both devices end up the same.
        let stale_delete = SyncOp {
            kind: SyncOpKind::TombstoneItem {
                deleted_at_ms: 1500,
            },
            ..stale_op
        };
        assert_eq!(
            apply_sync_op(Some(&saved), Some(&hlc_new), &stale_delete),
            MergeOutcome::Erased
        );
    }

    #[test]
    fn local_only_item_never_applies_from_remote_sync() {
        let id = ItemId::from_unix_ms(1000, [4; 10]);
        let mut secret = sample_item(id, 1000);
        secret.is_local_only = true;
        let op = SyncOp {
            op_id: ItemId::from_unix_ms(1000, [5; 10]),
            hlc: Hlc::new(1000, 0, DeviceId::new("mac-1")),
            item_id: id,
            kind: SyncOpKind::InsertItem {
                item: Box::new(secret),
            },
        };
        assert_eq!(apply_sync_op(None, None, &op), MergeOutcome::Ignored);
    }
}
