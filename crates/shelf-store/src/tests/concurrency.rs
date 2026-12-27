//! Two-handle concurrency tests verifying cross-connection SQLite WAL serialisation, atomic
//! inbox idempotency, `PRAGMA data_version` settings refresh, retention vs. starring, and vector
//! revision visibility.

use std::fs;
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::time::Duration;

use rusqlite::{Transaction, TransactionBehavior, params};
use shelf_core::{Clock, FakeClock, PrivacyPolicy};
use shelf_protocol::{ContentKind, DeviceId};

use super::{capture, open, rep, text};
use crate::{
    AtomicInboxIngestOutcome, BatchEntryOutcome, BatchHandfulSpec, BatchIngestEntry,
    BatchIngestOutcome, DEFAULT_VECTOR_DIM, INLINE_BLOB_MAX_BYTES, InboxIdempotencySpec,
    IngestMeta, IngestOptions, StoreError, embed_input_for_item, embed_text_hash,
    ingest_batch_with_idempotency, ingest_clipboard_items_with_idempotency, quantise_int8,
};

const DAY_MS: u64 = 86_400_000;

fn unit_vec(seed: f32) -> (f32, Vec<u8>) {
    let dim = usize::from(DEFAULT_VECTOR_DIM);
    let raw: Vec<f32> = (0..dim)
        .map(|i| ((i as f32 + 1.0) * 0.013 + seed).sin())
        .collect();
    quantise_int8(&raw, dim).unwrap()
}

#[test]
fn two_handles_atomic_inbox_idempotency_hit_and_conflict() {
    let data = tempfile::tempdir().unwrap();
    let mirror_parent = tempfile::tempdir().unwrap();
    let mirror_dir = mirror_parent.path().join("Shelf");
    let clock = FakeClock::new(1_766_800_000_000);
    let mut handle_a = open(data.path(), "mac");
    let mut handle_b = open(data.path(), "mac");
    let device = DeviceId::new("mac");
    let options = IngestOptions::default();
    let meta = IngestMeta {
        options: &options,
        actor: None,
        provenance: None,
    };

    handle_a.set_mirror_latest_dir(Some(&mirror_dir)).unwrap();
    assert!(handle_b.sync_cached_settings().unwrap());

    let first = ingest_clipboard_items_with_idempotency(
        &mut handle_a,
        &[vec![text("alpha payload")]],
        None,
        &PrivacyPolicy::default(),
        &device,
        &clock,
        &meta,
        Some(InboxIdempotencySpec {
            token_id: "tok_phone",
            key: "idem-1",
            payload_hash: "hash_alpha",
        }),
    )
    .unwrap();
    let a_id = match first {
        AtomicInboxIngestOutcome::Stored {
            item,
            deduplicated: false,
            ..
        } => item.id,
        other => panic!("expected Stored(new), got {other:?}"),
    };
    assert_eq!(handle_a.stats().unwrap().active_items, 1);
    assert_eq!(
        fs::read_to_string(mirror_dir.join("latest.txt")).unwrap(),
        "alpha payload"
    );

    // Same key and payload hash on handle B -> IdempotencyHit, zero extra clips stored.
    clock.advance(1_000);
    let hit = ingest_clipboard_items_with_idempotency(
        &mut handle_b,
        &[vec![text("alpha payload")]],
        None,
        &PrivacyPolicy::default(),
        &device,
        &clock,
        &meta,
        Some(InboxIdempotencySpec {
            token_id: "tok_phone",
            key: "idem-1",
            payload_hash: "hash_alpha",
        }),
    )
    .unwrap();
    match hit {
        AtomicInboxIngestOutcome::IdempotencyHit(rec) => {
            assert_eq!(rec.item_id, a_id);
            assert_eq!(rec.kind, ContentKind::Text);
            assert_eq!(rec.byte_size, "alpha payload".len() as u64);
        }
        other => panic!("expected IdempotencyHit, got {other:?}"),
    }
    assert_eq!(handle_b.stats().unwrap().active_items, 1);

    // Same key with different payload hash -> IdempotencyConflict, zero clips/blobs/mirror writes.
    clock.advance(1_000);
    let conflict = ingest_clipboard_items_with_idempotency(
        &mut handle_b,
        &[vec![text("beta payload")]],
        None,
        &PrivacyPolicy::default(),
        &device,
        &clock,
        &meta,
        Some(InboxIdempotencySpec {
            token_id: "tok_phone",
            key: "idem-1",
            payload_hash: "hash_beta",
        }),
    )
    .unwrap();
    assert_eq!(conflict, AtomicInboxIngestOutcome::IdempotencyConflict);
    assert_eq!(handle_a.stats().unwrap().active_items, 1);
    assert_eq!(handle_b.stats().unwrap().active_items, 1);
    assert_eq!(
        fs::read_to_string(mirror_dir.join("latest.txt")).unwrap(),
        "alpha payload"
    );
}

#[test]
fn two_handles_parallel_threads_same_idempotency_key() {
    let data = tempfile::tempdir().unwrap();
    let handle_a = open(data.path(), "mac");
    let handle_b = open(data.path(), "mac");
    let barrier = Arc::new(Barrier::new(2));

    let spawn_worker = |mut store, barrier: Arc<Barrier>| {
        #[expect(
            clippy::disallowed_methods,
            reason = "test: verifies cross-handle SQLite BEGIN IMMEDIATE serialisation"
        )]
        std::thread::spawn(move || {
            let clock = FakeClock::new(1_766_800_000_000);
            let device = DeviceId::new("mac");
            let options = IngestOptions::default();
            let meta = IngestMeta {
                options: &options,
                actor: None,
                provenance: None,
            };
            barrier.wait();
            ingest_clipboard_items_with_idempotency(
                &mut store,
                &[vec![text("parallel race payload")]],
                None,
                &PrivacyPolicy::default(),
                &device,
                &clock,
                &meta,
                Some(InboxIdempotencySpec {
                    token_id: "tok_race",
                    key: "race-key-1",
                    payload_hash: "hash_parallel_race",
                }),
            )
            .unwrap()
        })
    };

    let t1 = spawn_worker(handle_a, Arc::clone(&barrier));
    let t2 = spawn_worker(handle_b, barrier);
    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();

    let mut stored_ids = Vec::new();
    let mut hit_ids = Vec::new();
    for outcome in [r1, r2] {
        match outcome {
            AtomicInboxIngestOutcome::Stored {
                item,
                deduplicated: false,
                ..
            } => stored_ids.push(item.id),
            AtomicInboxIngestOutcome::IdempotencyHit(rec) => hit_ids.push(rec.item_id),
            other => panic!("unexpected parallel outcome: {other:?}"),
        }
    }
    assert_eq!(stored_ids.len(), 1);
    assert_eq!(hit_ids.len(), 1);
    assert_eq!(stored_ids[0], hit_ids[0]);

    let verify = open(data.path(), "mac");
    assert_eq!(verify.stats().unwrap().active_items, 1);
}

#[test]
fn two_handles_sync_cached_settings_propagates_enable_and_disable() {
    let data = tempfile::tempdir().unwrap();
    let mirror_parent = tempfile::tempdir().unwrap();
    let mirror_dir = mirror_parent.path().join("Shelf");
    let clock = FakeClock::new(1_766_800_000_000);
    let mut handle_a = open(data.path(), "mac");
    let mut handle_b = open(data.path(), "mac");

    assert!(handle_a.mirror_latest_dir().is_none());
    assert!(handle_b.mirror_latest_dir().is_none());
    assert!(!handle_b.sync_cached_settings().unwrap());
    let dv0 = handle_b.data_version().unwrap();

    // Handle A enables mirror -> handle B detects via PRAGMA data_version and reloads Some(dir).
    handle_a.set_mirror_latest_dir(Some(&mirror_dir)).unwrap();
    assert_ne!(handle_b.data_version().unwrap(), dv0);
    assert!(handle_b.sync_cached_settings().unwrap());
    assert_eq!(handle_b.mirror_latest_dir(), Some(mirror_dir.as_path()));
    // Second call with no intervening external commit returns Ok(false).
    assert!(!handle_b.sync_cached_settings().unwrap());

    let txt_path = mirror_dir.join("latest.txt");
    capture(&mut handle_b, &[vec![text("while enabled")]], None, &clock);
    assert_eq!(fs::read_to_string(&txt_path).unwrap(), "while enabled");

    // Handle A disables mirror -> handle B refreshes on ingest and writes nothing.
    handle_a.set_mirror_latest_dir(None).unwrap();
    assert!(!txt_path.exists());
    clock.advance(1_000);
    capture(&mut handle_b, &[vec![text("after disable")]], None, &clock);
    assert!(handle_b.mirror_latest_dir().is_none());
    assert!(!txt_path.exists());
}

#[test]
fn two_handles_concurrent_star_beats_retention_erase() {
    let data = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_800_000_000);
    let mut handle_a = open(data.path(), "mac");
    let mut handle_b = open(data.path(), "mac");

    let old_starred = capture(
        &mut handle_a,
        &[vec![text("keep me starred")]],
        None,
        &clock,
    );
    let old_doomed = capture(&mut handle_a, &[vec![text("expire me")]], None, &clock);

    clock.advance(31 * DAY_MS);
    let cutoff = clock.now_unix_ms() - 30 * DAY_MS;

    // Hold an IMMEDIATE transaction on handle A while starring old_starred.
    let tx_a = Transaction::new_unchecked(&handle_a.conn, TransactionBehavior::Immediate).unwrap();
    tx_a.execute(
        "UPDATE items SET is_saved = 1 WHERE id = ?1",
        params![old_starred.id.to_string()],
    )
    .unwrap();

    // Handle B must wait for the write lock before selecting retention candidates, so it cannot
    // snapshot old_starred while handle A is starring it.
    handle_b
        .conn
        .busy_timeout(Duration::from_millis(50))
        .unwrap();
    let blocked = handle_b.erase_expired_locally(cutoff, 100, &clock);
    assert!(
        matches!(blocked, Err(StoreError::Busy)),
        "expected Busy while handle A holds write lock, got {blocked:?}"
    );
    handle_b.conn.busy_timeout(Duration::from_secs(5)).unwrap();

    // Handle A commits the star; handle B now erases only the unstarred expired clip.
    tx_a.commit().unwrap();
    let report = handle_b.erase_expired_locally(cutoff, 100, &clock).unwrap();
    assert_eq!(report.erased, 1);

    let kept = handle_b.get_item(old_starred.id).unwrap().unwrap();
    assert!(kept.is_saved);
    assert!(handle_b.get_item(old_doomed.id).unwrap().is_none());
}

#[test]
fn two_handles_vector_revision_advances_across_handles() {
    let data = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_800_000_000);
    let mut handle_a = open(data.path(), "mac");
    let handle_b = open(data.path(), "mac");

    let item = capture(
        &mut handle_a,
        &[vec![text("semantic target")]],
        None,
        &clock,
    );
    let input = embed_input_for_item(item.title.as_deref(), &item.search_text);
    let text_hash = embed_text_hash(&input);

    let rev0 = handle_b.vector_revision().unwrap();
    assert_eq!(rev0, (0, 0));

    let (scale1, bytes1) = unit_vec(0.1);
    assert!(
        handle_a
            .set_item_vector(
                item.id,
                &text_hash,
                "test-model",
                "v1",
                DEFAULT_VECTOR_DIM,
                scale1,
                &bytes1,
                clock.now_unix_ms(),
            )
            .unwrap()
    );
    let rev1 = handle_b.vector_revision().unwrap();
    assert_eq!(rev1.0, 1);
    assert_ne!(rev1, rev0);

    // In-place replacement at the same timestamp still advances revision via generation counter.
    let (scale2, bytes2) = unit_vec(1.7);
    assert!(
        handle_a
            .set_item_vector(
                item.id,
                &text_hash,
                "test-model",
                "v1",
                DEFAULT_VECTOR_DIM,
                scale2,
                &bytes2,
                clock.now_unix_ms(),
            )
            .unwrap()
    );
    let rev2 = handle_b.vector_revision().unwrap();
    assert_eq!(rev2.0, 1);
    assert_ne!(rev2.1, rev1.1);

    // Removing vectors advances revision again and drops active count to 0.
    assert_eq!(handle_a.clear_vector_cache(None).unwrap(), 1);
    let rev3 = handle_b.vector_revision().unwrap();
    assert_eq!(rev3.0, 0);
    assert_ne!(rev3, rev2);
}

fn count_blob_files(root: &Path) -> usize {
    fn walk(dir: &Path, count: &mut usize) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, count);
            } else if path.is_file() {
                *count += 1;
            }
        }
    }
    let mut count = 0;
    walk(&root.join("blobs"), &mut count);
    count
}

fn large_blob_bytes(seed: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(INLINE_BLOB_MAX_BYTES + 2_048);
    out.extend_from_slice(b"PK\x03\x04");
    for i in 0..(INLINE_BLOB_MAX_BYTES + 2_044) {
        out.push(seed.wrapping_add((i.wrapping_mul(31) ^ (i >> 3)) as u8));
    }
    out
}

#[test]
fn two_handles_stale_mirror_handle_erase_and_hide_remove_latest_file() {
    let data = tempfile::tempdir().unwrap();
    let mirror_parent = tempfile::tempdir().unwrap();
    let mirror_dir = mirror_parent.path().join("Shelf");
    let clock = FakeClock::new(1_766_850_000_000);

    // Open B and C while mirroring is disabled so both hold stale mirror_latest_dir == None.
    let mut handle_a = open(data.path(), "mac");
    let mut handle_b = open(data.path(), "mac");
    let mut handle_c = open(data.path(), "mac");
    assert!(handle_b.mirror_latest_dir().is_none());
    assert!(handle_c.mirror_latest_dir().is_none());

    // Handle A enables mirroring and populates latest.txt.
    handle_a.set_mirror_latest_dir(Some(&mirror_dir)).unwrap();
    let first = capture(
        &mut handle_a,
        &[vec![text("secret erase target")]],
        None,
        &clock,
    );
    let txt_path = mirror_dir.join("latest.txt");
    assert_eq!(
        fs::read_to_string(&txt_path).unwrap(),
        "secret erase target"
    );

    // Handle B erases WITHOUT manually calling sync_cached_settings(): latest.txt must vanish.
    let report = handle_b.erase_item(first.id, &clock).unwrap();
    assert_eq!(report.erased, 1);
    assert!(!txt_path.exists());

    // Handle A captures another clip; handle C hides it WITHOUT manual sync: latest.txt vanishes.
    clock.advance(1_000);
    let second = capture(
        &mut handle_a,
        &[vec![text("secret hide target")]],
        None,
        &clock,
    );
    assert_eq!(fs::read_to_string(&txt_path).unwrap(), "secret hide target");
    assert!(handle_c.hide_item(second.id, &clock).unwrap());
    assert!(!txt_path.exists());
}

#[test]
fn two_handles_concurrent_overlapping_batch_and_handful_idempotency_race() {
    // Case A: identical overlapping batch + handful race behind a Barrier.
    let data = tempfile::tempdir().unwrap();
    let handle_a = open(data.path(), "mac");
    let handle_b = open(data.path(), "mac");
    let barrier = Arc::new(Barrier::new(2));

    let spawn_identical = |mut store, barrier: Arc<Barrier>| {
        #[expect(
            clippy::disallowed_methods,
            reason = "test: verifies concurrent two-handle atomic batch/handful idempotency"
        )]
        std::thread::spawn(move || {
            let clock = FakeClock::new(1_766_900_000_000);
            let device = DeviceId::new("mac");
            let opts = IngestOptions::default();
            let p1 = [vec![text("batch member one")]];
            let p2 = [vec![text("batch member two")]];
            let entries = [
                BatchIngestEntry {
                    pasteboard_items: &p1,
                    source_app: None,
                    options: &opts,
                    actor: None,
                    provenance: None,
                    idempotency: Some(InboxIdempotencySpec {
                        token_id: "tok_batch",
                        key: "m1-idem",
                        payload_hash: "hash_m1",
                    }),
                    role: Some("note"),
                },
                BatchIngestEntry {
                    pasteboard_items: &p2,
                    source_app: None,
                    options: &opts,
                    actor: None,
                    provenance: None,
                    idempotency: Some(InboxIdempotencySpec {
                        token_id: "tok_batch",
                        key: "m2-idem",
                        payload_hash: "hash_m2",
                    }),
                    role: Some("log"),
                },
            ];
            let hspec = BatchHandfulSpec {
                title: Some("Race bundle"),
                mark_saved: false,
                source_app: None,
                actor: None,
                provenance: None,
                idempotency_token_id: Some("tok_batch"),
                idempotency_key: Some("handful-idem"),
            };
            let bspec = InboxIdempotencySpec {
                token_id: "tok_batch",
                key: "batch-receipt",
                payload_hash: "hash_batch_same",
            };
            barrier.wait();
            ingest_batch_with_idempotency(
                &mut store,
                &entries,
                Some(&hspec),
                Some(bspec),
                &PrivacyPolicy::default(),
                &device,
                &clock,
            )
            .unwrap()
        })
    };

    let t1 = spawn_identical(handle_a, Arc::clone(&barrier));
    let t2 = spawn_identical(handle_b, barrier);
    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();

    let mut committed_handful_ids = Vec::new();
    let mut replay_ids = Vec::new();
    for outcome in [r1, r2] {
        match outcome {
            BatchIngestOutcome::Committed {
                entries,
                handful: Some(h),
                ..
            } => {
                assert_eq!(entries.len(), 2);
                assert_eq!(h.members.len(), 2);
                match h.entry {
                    BatchEntryOutcome::Stored { item, .. } => {
                        committed_handful_ids.push(item.id);
                    }
                    other => panic!("expected stored handful, got {other:?}"),
                }
            }
            BatchIngestOutcome::BatchIdempotencyHit(rec) => replay_ids.push(rec.item_id),
            other => panic!("unexpected identical batch race outcome: {other:?}"),
        }
    }
    assert_eq!(committed_handful_ids.len(), 1);
    assert_eq!(replay_ids.len(), 1);
    assert_eq!(committed_handful_ids[0], replay_ids[0]);
    assert_eq!(open(data.path(), "mac").stats().unwrap().active_items, 3);

    // Case B: conflicting payload on a shared item key must leave zero partial member writes.
    let mut seed = open(data.path(), "mac");
    let seed_clock = FakeClock::new(1_766_900_010_000);
    let opts = IngestOptions::default();
    let meta = IngestMeta {
        options: &opts,
        actor: None,
        provenance: None,
    };
    ingest_clipboard_items_with_idempotency(
        &mut seed,
        &[vec![text("original shared item")]],
        None,
        &PrivacyPolicy::default(),
        &DeviceId::new("mac"),
        &seed_clock,
        &meta,
        Some(InboxIdempotencySpec {
            token_id: "tok_conflict",
            key: "shared-item-key",
            payload_hash: "digest_orig",
        }),
    )
    .unwrap();
    let baseline = seed.stats().unwrap().active_items;
    drop(seed);

    let c_a = open(data.path(), "mac");
    let c_b = open(data.path(), "mac");
    let c_barrier = Arc::new(Barrier::new(2));
    let spawn_conflict =
        |mut store, barrier: Arc<Barrier>, fresh_text: &'static str, bkey: &'static str| {
            #[expect(
                clippy::disallowed_methods,
                reason = "test: verifies zero partial writes under conflicting concurrent batches"
            )]
            std::thread::spawn(move || {
                let clock = FakeClock::new(1_766_900_020_000);
                let device = DeviceId::new("mac");
                let opts = IngestOptions::default();
                let p_fresh = [vec![text(fresh_text)]];
                let p_bad = [vec![text("conflicting payload")]];
                let entries = [
                    BatchIngestEntry {
                        pasteboard_items: &p_fresh,
                        source_app: None,
                        options: &opts,
                        actor: None,
                        provenance: None,
                        idempotency: None,
                        role: Some("note"),
                    },
                    BatchIngestEntry {
                        pasteboard_items: &p_bad,
                        source_app: None,
                        options: &opts,
                        actor: None,
                        provenance: None,
                        idempotency: Some(InboxIdempotencySpec {
                            token_id: "tok_conflict",
                            key: "shared-item-key",
                            payload_hash: "digest_conflict",
                        }),
                        role: Some("log"),
                    },
                ];
                let hspec = BatchHandfulSpec {
                    title: Some("Should rollback"),
                    mark_saved: false,
                    source_app: None,
                    actor: None,
                    provenance: None,
                    idempotency_token_id: None,
                    idempotency_key: None,
                };
                let bspec = InboxIdempotencySpec {
                    token_id: "tok_conflict",
                    key: bkey,
                    payload_hash: fresh_text,
                };
                barrier.wait();
                ingest_batch_with_idempotency(
                    &mut store,
                    &entries,
                    Some(&hspec),
                    Some(bspec),
                    &PrivacyPolicy::default(),
                    &device,
                    &clock,
                )
                .unwrap()
            })
        };
    let ct1 = spawn_conflict(c_a, Arc::clone(&c_barrier), "fresh-member-a", "batch-c-1");
    let ct2 = spawn_conflict(c_b, c_barrier, "fresh-member-b", "batch-c-2");
    assert_eq!(ct1.join().unwrap(), BatchIngestOutcome::IdempotencyConflict);
    assert_eq!(ct2.join().unwrap(), BatchIngestOutcome::IdempotencyConflict);
    assert_eq!(
        open(data.path(), "mac").stats().unwrap().active_items,
        baseline
    );
}

#[test]
fn mid_batch_failure_rolls_back_rows_and_on_disk_blobs() {
    let data = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_950_000_000);
    let device = DeviceId::new("mac");
    let opts = IngestOptions::default();
    let mut store = open(data.path(), "mac");

    // Case A: invalid Handful role after member 1 (which carries an on-disk blob > 4 KiB).
    let big_a = large_blob_bytes(11);
    let p1 = [vec![rep("public.zip-archive", &big_a)]];
    let p2 = [vec![text("member two text")]];
    let bad_entries = [
        BatchIngestEntry {
            pasteboard_items: &p1,
            source_app: None,
            options: &opts,
            actor: None,
            provenance: None,
            idempotency: None,
            role: Some("archive"),
        },
        BatchIngestEntry {
            pasteboard_items: &p2,
            source_app: None,
            options: &opts,
            actor: None,
            provenance: None,
            idempotency: None,
            role: Some("bad role!"),
        },
    ];
    let hspec = BatchHandfulSpec {
        title: Some("Invalid role bundle"),
        mark_saved: false,
        source_app: None,
        actor: None,
        provenance: None,
        idempotency_token_id: None,
        idempotency_key: None,
    };
    let err = ingest_batch_with_idempotency(
        &mut store,
        &bad_entries,
        Some(&hspec),
        None,
        &PrivacyPolicy::default(),
        &device,
        &clock,
    );
    assert!(
        matches!(err, Err(StoreError::Io(_))),
        "expected Io(InvalidInput), got {err:?}"
    );
    assert_eq!(store.stats().unwrap().active_items, 0);
    let inline_count: i64 = store
        .conn
        .query_row("SELECT count(*) FROM inline_blobs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(inline_count, 0);
    assert_eq!(count_blob_files(data.path()), 0);

    // Case B: conflicting item-2 idempotency key after large member 1 rolls back everything.
    let meta = IngestMeta {
        options: &opts,
        actor: None,
        provenance: None,
    };
    ingest_clipboard_items_with_idempotency(
        &mut store,
        &[vec![text("pre-seeded clip")]],
        None,
        &PrivacyPolicy::default(),
        &device,
        &clock,
        &meta,
        Some(InboxIdempotencySpec {
            token_id: "tok_rb",
            key: "item-2-key",
            payload_hash: "digest_old",
        }),
    )
    .unwrap();
    let blobs_before = count_blob_files(data.path());

    let big_b = large_blob_bytes(47);
    let m1 = [vec![rep("public.zip-archive", &big_b)]];
    let m2 = [vec![text("different item 2")]];
    let conflict_entries = [
        BatchIngestEntry {
            pasteboard_items: &m1,
            source_app: None,
            options: &opts,
            actor: None,
            provenance: None,
            idempotency: None,
            role: Some("archive"),
        },
        BatchIngestEntry {
            pasteboard_items: &m2,
            source_app: None,
            options: &opts,
            actor: None,
            provenance: None,
            idempotency: Some(InboxIdempotencySpec {
                token_id: "tok_rb",
                key: "item-2-key",
                payload_hash: "digest_new",
            }),
            role: Some("note"),
        },
    ];
    let outcome = ingest_batch_with_idempotency(
        &mut store,
        &conflict_entries,
        Some(&hspec),
        None,
        &PrivacyPolicy::default(),
        &device,
        &clock,
    )
    .unwrap();
    assert_eq!(outcome, BatchIngestOutcome::IdempotencyConflict);
    assert_eq!(store.stats().unwrap().active_items, 1);
    assert_eq!(count_blob_files(data.path()), blobs_before);
}

#[test]
fn two_handles_trigger_request_id_deduplicates_and_conflicts() {
    use crate::{AtomicInboxTriggerOutcome, InboxTokenScope};

    let data = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_800_000_000);
    let mut handle_a = open(data.path(), "mac");
    let handle_b = open(data.path(), "mac");
    let tok = handle_a
        .create_inbox_token("Phone", InboxTokenScope::ReadWrite, &clock)
        .unwrap();

    let first = match handle_a
        .record_inbox_trigger_with_request_id(
            &tok.token,
            "ask_agent",
            None,
            Some("hello"),
            false,
            Some("req-cross-1"),
            &clock,
        )
        .unwrap()
    {
        AtomicInboxTriggerOutcome::Recorded { event, .. } => *event,
        other => panic!("expected Recorded on handle A, got {other:?}"),
    };

    clock.advance(2_000);
    match handle_b
        .record_inbox_trigger_with_request_id(
            &tok.token,
            "ask_agent",
            None,
            Some("hello"),
            false,
            Some("req-cross-1"),
            &clock,
        )
        .unwrap()
    {
        AtomicInboxTriggerOutcome::Deduplicated { event, .. } => {
            assert_eq!(event.seq, first.seq);
            assert_eq!(event.event_id, first.event_id);
        }
        other => panic!("expected Deduplicated on handle B, got {other:?}"),
    }

    assert_eq!(
        handle_b
            .record_inbox_trigger_with_request_id(
                &tok.token,
                "summarise",
                None,
                Some("hello"),
                false,
                Some("req-cross-1"),
                &clock,
            )
            .unwrap(),
        AtomicInboxTriggerOutcome::RequestIdConflict
    );
    assert_eq!(handle_a.events_after(0, 20).unwrap().len(), 1);
}
