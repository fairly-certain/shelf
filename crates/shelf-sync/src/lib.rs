//! Sovereign end-to-end encrypted P2P clipboard sync over `iroh 1.6` for Shelf.
//!
//! - Zero third-party cloud accounts, zero public `n0` relay/discovery presets.
//! - Mutual Ed25519 endpoint authentication with fail-closed peer allowlisting.
//! - Hybrid post-quantum TLS 1.3 (`X25519MLKEM768` preferred first via `aws-lc-rs`, zero 0-RTT).
//! - Eager metadata + compact blob/thumbnail sync (`<= 64 KiB`) with lazy BLAKE3-verified
//!   on-demand full-resolution blob transfer.
//! - Strict `is_local_only` isolation on both egress and ingress.

#![forbid(unsafe_code)]

pub mod endpoint;
pub mod engine;
pub mod error;
pub mod identity;
pub mod node;
pub mod ticket;
pub mod wire;

pub use endpoint::{ALPN_SHELF_SYNC_V1, EndpointOptions, RelayPolicy, is_public_n0_domain};
pub use engine::{FetchCallback, MutationCallback, PeerSyncReport, SyncContext};
pub use error::SyncError;
pub use identity::{
    DEFAULT_SYNC_PORT, SYNC_IDENTITY_FILENAME, default_device_label, detect_direct_addrs,
    device_id_for_data_dir, identity_key_path, load_or_create_secret_key,
};
pub use node::{SyncNode, SyncNodeConfig};
pub use ticket::{PAIRING_TICKET_VERSION, PairingTicket};
pub use wire::{
    INLINE_BLOB_MAX_BYTES, INLINE_THUMB_MAX_BYTES, MAX_FETCH_BLOB_BYTES, WIRE_PROTOCOL_VERSION,
};

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_core::{
        ClassificationInput, FakeClock, ParsedQuery, agent_source_app, classify, hash_bytes,
    };
    use shelf_protocol::{
        ClipItem, ContentKind, DeviceId, ImageFormat, ImageMeta, ItemDetails, ItemId,
        RepresentationMeta,
    };
    use shelf_store::{DedupeMode, ShelfStore, StoreConfig};

    fn insert_text(
        store: &mut ShelfStore,
        device: &str,
        ts: u64,
        seq: u8,
        text: &str,
        is_local_only: bool,
        agent: Option<&str>,
    ) -> ItemId {
        let clock = FakeClock::new(ts);
        let blob_hash = store.blobs().put_blob(text.as_bytes()).unwrap();
        let cls = classify(&ClassificationInput {
            plain_text: Some(text),
            ..Default::default()
        });
        let item = ClipItem {
            id: ItemId::from_unix_ms(ts, [seq; 10]),
            created_at_ms: ts,
            updated_at_ms: ts,
            origin_device: DeviceId::new(device),
            kind: cls.kind,
            details: cls.details,
            title: cls.title,
            preview_text: cls.preview_text,
            search_text: cls.search_text,
            content_hash: blob_hash,
            source_app: agent.map(agent_source_app),
            source_url: None,
            representations: vec![RepresentationMeta {
                uti: "public.utf8-plain-text".into(),
                mime: "text/plain".into(),
                blob_hash,
                byte_size: text.len() as u64,
                item_index: 0,
            }],
            is_saved: false,
            is_local_only,
            deleted_at_ms: None,
        };
        let (id, _) = store
            .insert_item(&item, DedupeMode::PreserveHistory, &clock)
            .unwrap();
        id
    }

    #[tokio::test]
    async fn bidirectional_e2ee_sync_lazy_blob_offline_catchup_and_local_only_guard() {
        let dir_mac = tempfile::tempdir().unwrap();
        let dir_linux = tempfile::tempdir().unwrap();
        let dir_rogue = tempfile::tempdir().unwrap();

        let node_mac = SyncNode::start(SyncNodeConfig::loopback(
            dir_mac.path().to_path_buf(),
            DeviceId::new("local:mac"),
            "macbook",
        ))
        .await
        .unwrap();
        let node_linux = SyncNode::start(SyncNodeConfig::loopback(
            dir_linux.path().to_path_buf(),
            DeviceId::new("local:linux"),
            "maybe-linux",
        ))
        .await
        .unwrap();
        let node_rogue = SyncNode::start(SyncNodeConfig::loopback(
            dir_rogue.path().to_path_buf(),
            DeviceId::new("local:rogue"),
            "rogue",
        ))
        .await
        .unwrap();

        // 1. Unpaired rogue peer attempting to sync with Mac is refused fail-closed.
        let mac_ticket = node_mac.pairing_ticket(None, &[]).unwrap();
        node_rogue.pair_ticket(&mac_ticket, None).unwrap();
        let rogue_err = node_rogue.sync_now(None).await.unwrap_err();
        assert!(
            matches!(rogue_err, SyncError::Connection(_) | SyncError::Wire(_)),
            "expected refused connection for unpaired rogue, got {rogue_err:?}"
        );

        // 2. Mutual pairing between Mac and Linux via shelf://pair?... URIs.
        let linux_ticket = node_linux.pairing_ticket(None, &[]).unwrap();
        let parsed_mac = PairingTicket::parse_uri(&mac_ticket.to_uri()).unwrap();
        let parsed_linux = PairingTicket::parse_uri(&linux_ticket.to_uri()).unwrap();
        node_mac.pair_ticket(&parsed_linux, None).unwrap();
        node_linux.pair_ticket(&parsed_mac, None).unwrap();

        // 3. Seed Mac with:
        //    - normal code clip (eager inline blob <= 64 KiB)
        //    - large 180 KiB synthetic image payload (lazy full blob + eager WebP thumb)
        //    - local-only secret (must NEVER cross the wire)
        let large_png = vec![0x42u8; 180 * 1024];
        let thumb_bytes = b"RIFF\x10\x00\x00\x00WEBPVP8 mock-thumb".to_vec();
        let (mac_code_id, large_blob_hash, thumb_hash) = {
            let mut store = ShelfStore::open(
                &StoreConfig::new(dir_mac.path().to_path_buf()),
                DeviceId::new("local:mac"),
            )
            .unwrap();
            let code_id = insert_text(
                &mut store,
                "local:mac",
                1_766_586_001_000,
                1,
                "pub fn synced_from_mac() -> bool { true }",
                false,
                Some("claude-code"),
            );
            let _secret_id = insert_text(
                &mut store,
                "local:mac",
                1_766_586_002_000,
                2,
                "top-secret-password-never-sync",
                true,
                None,
            );
            let large_hash = store.blobs().put_blob(&large_png).unwrap();
            let th = store.blobs().put_thumb_bytes(&thumb_bytes).unwrap();
            let img_item = ClipItem {
                id: ItemId::from_unix_ms(1_766_586_003_000, [3; 10]),
                created_at_ms: 1_766_586_003_000,
                updated_at_ms: 1_766_586_003_000,
                origin_device: DeviceId::new("local:mac"),
                kind: ContentKind::Image,
                details: ItemDetails::Image(ImageMeta {
                    width: 2880,
                    height: 1800,
                    format: ImageFormat::Png,
                    byte_size: large_png.len() as u64,
                    thumb_hash: Some(th),
                }),
                title: Some("PNG · 2880×1800".into()),
                preview_text: "PNG · 2880×1800".into(),
                search_text: "screenshot highres diagram".into(),
                // Real captures hash every representation together, so this never equals a blob hash.
                content_hash: hash_bytes(&large_hash.0),
                source_app: None,
                source_url: None,
                representations: vec![RepresentationMeta {
                    uti: "public.png".into(),
                    mime: "image/png".into(),
                    blob_hash: large_hash,
                    byte_size: large_png.len() as u64,
                    item_index: 0,
                }],
                is_saved: true,
                is_local_only: false,
                deleted_at_ms: None,
            };
            let clock = FakeClock::new(1_766_586_003_000);
            store
                .insert_item(&img_item, DedupeMode::PreserveHistory, &clock)
                .unwrap();
            (code_id, large_hash, th)
        };

        // Seed Linux with its own snippet before syncing.
        {
            let mut store = ShelfStore::open(
                &StoreConfig::new(dir_linux.path().to_path_buf()),
                DeviceId::new("local:linux"),
            )
            .unwrap();
            insert_text(
                &mut store,
                "local:linux",
                1_766_586_004_000,
                4,
                "https://fairlycertain.dev/linux-note",
                false,
                None,
            );
        }

        // 4. Bidirectional sync initiated by Linux: pulls Mac's 2 shareable items, pushes Linux's 1.
        let reports = node_linux.sync_now(None).await.unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].pulled_applied, 2);
        assert_eq!(reports[0].pushed_ops, 1);

        // Verify Linux received Mac's code + image metadata + WebP thumb, did NOT receive secret,
        // and did NOT eagerly pull the 180 KiB full-res PNG.
        {
            let linux_store = ShelfStore::open(
                &StoreConfig::new(dir_linux.path().to_path_buf()),
                DeviceId::new("local:linux"),
            )
            .unwrap();
            assert!(linux_store.get_item(mac_code_id).unwrap().is_some());
            assert!(
                linux_store
                    .search(&ParsedQuery::parse("top-secret-password"), 10, 0)
                    .unwrap()
                    .items
                    .is_empty(),
                "is_local_only item must never cross sync"
            );
            assert!(linux_store.blobs().get_thumb(thumb_hash).unwrap().is_some());
            assert!(!linux_store.blobs().has_blob(large_blob_hash));
        }

        // Verify Mac received Linux's link!
        {
            let mac_store = ShelfStore::open(
                &StoreConfig::new(dir_mac.path().to_path_buf()),
                DeviceId::new("local:mac"),
            )
            .unwrap();
            let hits = mac_store
                .search(&ParsedQuery::parse("linux-note"), 10, 0)
                .unwrap()
                .items;
            assert_eq!(hits.len(), 1);
        }

        // 5. Lazy on-demand fetch pulls the 180 KiB PNG to Linux and verifies BLAKE3 integrity!
        let fetched = node_linux
            .fetch_missing_blob(large_blob_hash, MAX_FETCH_BLOB_BYTES)
            .await
            .unwrap();
        assert!(fetched);
        {
            let linux_store = ShelfStore::open(
                &StoreConfig::new(dir_linux.path().to_path_buf()),
                DeviceId::new("local:linux"),
            )
            .unwrap();
            let restored = linux_store
                .blobs()
                .get_blob(large_blob_hash)
                .unwrap()
                .unwrap();
            assert_eq!(hash_bytes(&restored), large_blob_hash);
            assert_eq!(restored.len(), large_png.len());
        }

        // 6. Offline catch-up + tombstone propagation: Mac tombstones code clip, Linux catches up.
        {
            let mut mac_store = ShelfStore::open(
                &StoreConfig::new(dir_mac.path().to_path_buf()),
                DeviceId::new("local:mac"),
            )
            .unwrap();
            let clock = FakeClock::new(1_766_586_010_000);
            assert!(mac_store.erase_item(mac_code_id, &clock).unwrap());
        }
        let catchup = node_linux.sync_now(None).await.unwrap();
        assert_eq!(catchup[0].pulled_applied, 1);
        assert_eq!(catchup[0].pushed_ops, 0);
        {
            let linux_store = ShelfStore::open(
                &StoreConfig::new(dir_linux.path().to_path_buf()),
                DeviceId::new("local:linux"),
            )
            .unwrap();
            assert!(
                linux_store
                    .search(&ParsedQuery::parse("synced_from_mac"), 10, 0)
                    .unwrap()
                    .items
                    .is_empty()
            );
        }

        // 7. Revoking Linux on Mac immediately refuses subsequent sync attempts, and re-pairing
        //    resets cursors cleanly.
        assert!(
            node_mac
                .revoke_peer(&node_linux.endpoint_id().to_string())
                .unwrap()
        );
        let revoked_err = node_linux.sync_now(None).await.unwrap_err();
        assert!(
            matches!(revoked_err, SyncError::Connection(_) | SyncError::Wire(_)),
            "expected refused connection after revocation, got {revoked_err:?}"
        );
        node_mac.pair_ticket(&parsed_linux, None).unwrap();
        let after_repair = node_linux.sync_now(None).await.unwrap();
        assert_eq!(after_repair.len(), 1);

        node_rogue.shutdown().await;
        node_linux.shutdown().await;
        node_mac.shutdown().await;
    }
}
