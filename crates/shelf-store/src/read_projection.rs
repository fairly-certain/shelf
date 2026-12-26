//! Shared policy-checked read projection for individual items and Handful bundles.

use shelf_core::AgentPolicy;
use shelf_protocol::{ClipItem, HANDFUL_UTI, HandfulManifest, ItemId};

use crate::StoreError;
use crate::db::ShelfStore;

/// Maximum serialized Handful manifest size loaded during policy-checked projection.
pub const MAX_HANDFUL_MANIFEST_BYTES: usize = 128 * 1024;

/// Result of projecting a single clip under an [`AgentPolicy`] and optional recency cutoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemReadStatus {
    /// Item exists, is allowed by policy, and falls within the window (or is saved).
    Visible(Box<ClipItem>),
    /// Item exists and is allowed by policy, but is unsaved and older than `cutoff_ms`.
    OutsideWindow,
    /// Policy denies reading this item.
    Denied,
    /// Item does not exist or has been soft-deleted.
    Missing,
}

/// One Handful member resolved under an [`AgentPolicy`] and optional recency cutoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedHandfulMember {
    pub item_id: ItemId,
    pub role: Option<String>,
    pub status: ItemReadStatus,
}

/// A Handful manifest with each member projected through [`ShelfStore::project_item_for_policy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedHandful {
    pub title: Option<String>,
    pub members: Vec<ProjectedHandfulMember>,
}

impl ShelfStore {
    /// Evaluates whether `id` may be read under `policy` and an optional recency `cutoff_ms`.
    pub fn project_item_for_policy(
        &self,
        id: ItemId,
        policy: &AgentPolicy,
        cutoff_ms: Option<u64>,
    ) -> Result<ItemReadStatus, StoreError> {
        if !policy.allow_read {
            return Ok(ItemReadStatus::Denied);
        }
        let Some(item) = self.get_item(id)? else {
            return Ok(ItemReadStatus::Missing);
        };
        if item.deleted_at_ms.is_some() {
            return Ok(ItemReadStatus::Missing);
        }
        let bundle_id = item.source_app.as_ref().map(|a| a.bundle_id.as_str());
        if !policy.can_read_item(item.is_local_only, bundle_id) {
            return Ok(ItemReadStatus::Denied);
        }
        if let Some(cutoff) = cutoff_ms
            && item.updated_at_ms < cutoff
            && !item.is_saved
        {
            return Ok(ItemReadStatus::OutsideWindow);
        }
        Ok(ItemReadStatus::Visible(Box::new(item)))
    }

    /// Loads and validates the [`HandfulManifest`] stored on `item`, returning `Ok(None)` when
    /// `item` is not a Handful or its manifest blob is missing, truncated, or invalid.
    pub fn load_handful_manifest(
        &self,
        item: &ClipItem,
    ) -> Result<Option<HandfulManifest>, StoreError> {
        let Some(rep) = item.representations.iter().find(|r| r.uti == HANDFUL_UTI) else {
            return Ok(None);
        };
        let Some((bytes, truncated)) =
            self.content_prefix(item.id, rep.blob_hash, MAX_HANDFUL_MANIFEST_BYTES)?
        else {
            return Ok(None);
        };
        if truncated {
            return Ok(None);
        }
        Ok(HandfulManifest::from_json_bytes(&bytes).ok())
    }

    /// Loads `item`'s Handful manifest and projects each member through
    /// [`Self::project_item_for_policy`]. Returns `Ok(None)` when no valid manifest is present.
    pub fn resolve_handful_for_policy(
        &self,
        item: &ClipItem,
        policy: &AgentPolicy,
        cutoff_ms: Option<u64>,
    ) -> Result<Option<ProjectedHandful>, StoreError> {
        let Some(manifest) = self.load_handful_manifest(item)? else {
            return Ok(None);
        };
        let mut members = Vec::with_capacity(manifest.members.len());
        for member in manifest.members {
            let status = self.project_item_for_policy(member.item_id, policy, cutoff_ms)?;
            members.push(ProjectedHandfulMember {
                item_id: member.item_id,
                role: member.role,
                status,
            });
        }
        Ok(Some(ProjectedHandful {
            title: manifest.title,
            members,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{DedupeMode, StoreConfig};
    use crate::ingest::{IngestOptions, RawRepresentation, ingest_clipboard_items};
    use shelf_core::{ClassificationInput, Clock, FakeClock, PrivacyPolicy, classify, hash_bytes};
    use shelf_protocol::{DeviceId, HandfulMember, SourceAppMeta};

    fn make_item(
        seq: u64,
        ts: u64,
        text: &str,
        bundle_id: Option<&str>,
        is_local_only: bool,
        is_saved: bool,
    ) -> ClipItem {
        let cls = classify(&ClassificationInput {
            plain_text: Some(text),
            ..Default::default()
        });
        let mut rand = [0u8; 10];
        rand[..8].copy_from_slice(&seq.to_be_bytes());
        ClipItem {
            id: ItemId::from_unix_ms(ts, rand),
            created_at_ms: ts,
            updated_at_ms: ts,
            origin_device: DeviceId::new("test-device"),
            kind: cls.kind,
            details: cls.details,
            title: cls.title,
            preview_text: cls.preview_text,
            search_text: cls.search_text,
            content_hash: hash_bytes(text.as_bytes()),
            source_app: bundle_id.map(|bundle| SourceAppMeta {
                bundle_id: bundle.to_owned(),
                name: bundle.to_owned(),
                accent_argb: None,
                icon_hash: None,
            }),
            source_url: None,
            representations: Vec::new(),
            is_saved,
            is_local_only,
            deleted_at_ms: None,
        }
    }

    fn open_store() -> (tempfile::TempDir, ShelfStore, FakeClock) {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("test-device"),
        )
        .unwrap();
        (dir, store, clock)
    }

    #[test]
    fn project_item_for_policy_covers_visible_missing_denied_and_window_rules() {
        let (_dir, mut store, clock) = open_store();
        let t0 = clock.now_unix_ms();

        let old_unsaved = make_item(
            1,
            t0,
            "old unsaved note",
            Some("com.apple.Notes"),
            false,
            false,
        );
        let (old_unsaved_id, _) = store
            .insert_item(&old_unsaved, DedupeMode::PreserveHistory, &clock)
            .unwrap();

        let old_saved = make_item(
            2,
            t0,
            "old saved note",
            Some("com.apple.Notes"),
            false,
            true,
        );
        let (old_saved_id, _) = store
            .insert_item(&old_saved, DedupeMode::PreserveHistory, &clock)
            .unwrap();

        let cutoff_ms = clock.advance(60_000);

        let fresh = make_item(
            3,
            cutoff_ms,
            "fresh allowed note",
            Some("com.apple.Notes"),
            false,
            false,
        );
        let (fresh_id, _) = store
            .insert_item(&fresh, DedupeMode::PreserveHistory, &clock)
            .unwrap();

        let local_only = make_item(
            4,
            cutoff_ms,
            "local secret",
            Some("com.apple.Notes"),
            true,
            false,
        );
        let (local_only_id, _) = store
            .insert_item(&local_only, DedupeMode::PreserveHistory, &clock)
            .unwrap();

        let blocked = make_item(
            5,
            cutoff_ms,
            "blocked app note",
            Some("com.example.Blocked"),
            false,
            false,
        );
        let (blocked_id, _) = store
            .insert_item(&blocked, DedupeMode::PreserveHistory, &clock)
            .unwrap();

        let deleted = make_item(
            6,
            cutoff_ms,
            "deleted note",
            Some("com.apple.Notes"),
            false,
            false,
        );
        let (deleted_id, _) = store
            .insert_item(&deleted, DedupeMode::PreserveHistory, &clock)
            .unwrap();
        assert!(store.hide_item(deleted_id, &clock).unwrap());

        let absent_id = ItemId::from_unix_ms(cutoff_ms, [9u8; 10]);

        let mut policy = AgentPolicy::default();
        policy
            .blocked_bundles
            .insert("com.example.blocked".to_owned());

        // Absent and soft-deleted items are Missing.
        assert_eq!(
            store
                .project_item_for_policy(absent_id, &policy, Some(cutoff_ms))
                .unwrap(),
            ItemReadStatus::Missing
        );
        assert_eq!(
            store
                .project_item_for_policy(deleted_id, &policy, Some(cutoff_ms))
                .unwrap(),
            ItemReadStatus::Missing
        );

        // Fresh allowed item is Visible.
        match store
            .project_item_for_policy(fresh_id, &policy, Some(cutoff_ms))
            .unwrap()
        {
            ItemReadStatus::Visible(item) => assert_eq!(item.id, fresh_id),
            other => panic!("expected Visible, got {other:?}"),
        }

        // Old unsaved item is OutsideWindow; old saved item remains Visible.
        assert_eq!(
            store
                .project_item_for_policy(old_unsaved_id, &policy, Some(cutoff_ms))
                .unwrap(),
            ItemReadStatus::OutsideWindow
        );
        match store
            .project_item_for_policy(old_saved_id, &policy, Some(cutoff_ms))
            .unwrap()
        {
            ItemReadStatus::Visible(item) => assert_eq!(item.id, old_saved_id),
            other => panic!("expected Visible for saved old item, got {other:?}"),
        }
        // Without a cutoff, old unsaved item is Visible.
        match store
            .project_item_for_policy(old_unsaved_id, &policy, None)
            .unwrap()
        {
            ItemReadStatus::Visible(item) => assert_eq!(item.id, old_unsaved_id),
            other => panic!("expected Visible without cutoff, got {other:?}"),
        }

        // Local-only and blocked-bundle items are Denied.
        assert_eq!(
            store
                .project_item_for_policy(local_only_id, &policy, Some(cutoff_ms))
                .unwrap(),
            ItemReadStatus::Denied
        );
        assert_eq!(
            store
                .project_item_for_policy(blocked_id, &policy, Some(cutoff_ms))
                .unwrap(),
            ItemReadStatus::Denied
        );

        // When allow_read is false, even a fresh allowed item is Denied.
        let closed = AgentPolicy {
            allow_read: false,
            ..policy
        };
        assert_eq!(
            store
                .project_item_for_policy(fresh_id, &closed, Some(cutoff_ms))
                .unwrap(),
            ItemReadStatus::Denied
        );
    }

    #[test]
    fn resolve_handful_for_policy_projects_mixed_members_and_skips_non_handful() {
        let (_dir, mut store, clock) = open_store();
        let t0 = clock.now_unix_ms();

        let old_unsaved = make_item(10, t0, "old member", Some("com.apple.Notes"), false, false);
        let (old_id, _) = store
            .insert_item(&old_unsaved, DedupeMode::PreserveHistory, &clock)
            .unwrap();

        let cutoff_ms = clock.advance(60_000);

        let visible = make_item(
            11,
            cutoff_ms,
            "visible member",
            Some("com.apple.Notes"),
            false,
            false,
        );
        let (visible_id, _) = store
            .insert_item(&visible, DedupeMode::PreserveHistory, &clock)
            .unwrap();

        let denied = make_item(
            12,
            cutoff_ms,
            "denied member",
            Some("com.example.Secret"),
            false,
            false,
        );
        let (denied_id, _) = store
            .insert_item(&denied, DedupeMode::PreserveHistory, &clock)
            .unwrap();

        let missing_id = ItemId::from_unix_ms(cutoff_ms, [0xAB; 10]);

        let manifest = HandfulManifest::new(
            Some("Mixed bundle".to_owned()),
            vec![
                HandfulMember {
                    item_id: visible_id,
                    role: Some("note".to_owned()),
                },
                HandfulMember {
                    item_id: old_id,
                    role: Some("log".to_owned()),
                },
                HandfulMember {
                    item_id: denied_id,
                    role: Some("secret".to_owned()),
                },
                HandfulMember {
                    item_id: missing_id,
                    role: None,
                },
            ],
        )
        .unwrap();
        let manifest_bytes = manifest.to_json_bytes().unwrap();

        let ingest_res = ingest_clipboard_items(
            &mut store,
            &[vec![
                RawRepresentation {
                    uti: "public.utf8-plain-text".to_owned(),
                    bytes: b"Handful: Mixed bundle".to_vec(),
                },
                RawRepresentation {
                    uti: HANDFUL_UTI.to_owned(),
                    bytes: manifest_bytes,
                },
            ]],
            None,
            &PrivacyPolicy::default(),
            &DeviceId::new("test-device"),
            &clock,
            &IngestOptions {
                title_override: Some("Mixed bundle".to_owned()),
                mark_saved: true,
                bypass_privacy_policy: true,
                ..Default::default()
            },
        )
        .unwrap();

        let handful_item = match ingest_res {
            crate::ingest::IngestOutcome::Stored { item, .. } => *item,
            other => panic!("expected Stored handful, got {other:?}"),
        };

        let mut policy = AgentPolicy::default();
        policy
            .blocked_bundles
            .insert("com.example.secret".to_owned());

        // Non-handful item returns None.
        let non_handful = store.get_item(visible_id).unwrap().unwrap();
        assert_eq!(
            store
                .resolve_handful_for_policy(&non_handful, &policy, Some(cutoff_ms))
                .unwrap(),
            None
        );

        let projected = store
            .resolve_handful_for_policy(&handful_item, &policy, Some(cutoff_ms))
            .unwrap()
            .expect("handful manifest should resolve");
        assert_eq!(projected.title.as_deref(), Some("Mixed bundle"));
        assert_eq!(projected.members.len(), 4);

        assert_eq!(projected.members[0].item_id, visible_id);
        assert_eq!(projected.members[0].role.as_deref(), Some("note"));
        assert!(matches!(
            projected.members[0].status,
            ItemReadStatus::Visible(ref item) if item.id == visible_id
        ));

        assert_eq!(projected.members[1].item_id, old_id);
        assert_eq!(projected.members[1].role.as_deref(), Some("log"));
        assert_eq!(projected.members[1].status, ItemReadStatus::OutsideWindow);

        assert_eq!(projected.members[2].item_id, denied_id);
        assert_eq!(projected.members[2].role.as_deref(), Some("secret"));
        assert_eq!(projected.members[2].status, ItemReadStatus::Denied);

        assert_eq!(projected.members[3].item_id, missing_id);
        assert_eq!(projected.members[3].role, None);
        assert_eq!(projected.members[3].status, ItemReadStatus::Missing);

        // When allow_read is false, even absent or deleted IDs return Denied (no existence oracle).
        let closed = AgentPolicy {
            allow_read: false,
            ..AgentPolicy::default()
        };
        let ghost_id = ItemId::from_unix_ms(clock.now_unix_ms(), [0xEE; 10]);
        assert_eq!(
            store
                .project_item_for_policy(ghost_id, &closed, None)
                .unwrap(),
            ItemReadStatus::Denied
        );
        assert_eq!(
            store
                .project_item_for_policy(missing_id, &closed, None)
                .unwrap(),
            ItemReadStatus::Denied
        );
    }
}
