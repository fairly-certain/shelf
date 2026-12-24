//! What another device can and cannot do to this one by what it says about clips.

use std::path::Path;

use super::{capture, erase, files_containing, files_under, open, png, rep, text, write};
use crate::transfer::LEGACY_ORIGIN;
use crate::{
    ContentPart, DedupeMode, Grant, Partial, PartialAccess, ShelfStore, StagedFile, StoreError,
    Unavailable,
};
use shelf_core::{FakeClock, ParsedQuery};
use shelf_protocol::{ClipItem, ContentHash, DeviceId, Hlc, ItemId, SyncOp, SyncOpKind};

const CANARY: &str = "zebrafinch-quartz-7731";

/// `item` as another device would announce it under an ID of its choosing.
fn announce(item: &ClipItem, id: u8, clock: &FakeClock) -> (i64, SyncOp) {
    let ms = clock.advance(1_000);
    let mut item = item.clone();
    item.id = ItemId::from_unix_ms(ms, [id; 10]);
    item.origin_device = DeviceId::new("other");
    let op = SyncOp {
        op_id: ItemId::from_unix_ms(ms, [id; 10]),
        hlc: Hlc::new(ms, 0, item.origin_device.clone()),
        item_id: item.id,
        kind: SyncOpKind::InsertItem {
            item: Box::new(item),
        },
    };
    (1, op)
}

fn receive(store: &mut ShelfStore, op: &(i64, SyncOp), content: &[StagedFile], clock: &FakeClock) {
    store
        .apply_remote_sync_ops_batch(std::slice::from_ref(op), content, clock)
        .unwrap();
}

fn granted(store: &ShelfStore, id: ItemId, hash: ContentHash) -> bool {
    match store.grant(id, ContentPart::Blob(hash)).unwrap() {
        Ok(Grant::Blob { .. }) => true,
        Err(Unavailable::Elsewhere) => false,
        other => panic!("{other:?}"),
    }
}

fn open_partial(store: &ShelfStore, id: ItemId, part: ContentPart) -> Partial {
    match store.open_partial(id, part).unwrap() {
        PartialAccess::Open(unread) => unread.read().unwrap(),
        other => panic!("{other:?}"),
    }
}

fn assert_clean(dir: &Path) {
    let left = files_containing(dir, &[CANARY.into()]);
    assert!(left.is_empty(), "still readable in {left:?}");
}

#[test]
fn naming_content_gives_a_peer_no_hold_on_it() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let formats = [vec![text(CANARY), rep("public.png", png(3))]];
    let own = capture(&mut store, &formats, None, &clock);
    let hash = own.representations[0].blob_hash;

    let mut named = own.clone();
    named.search_text = "harmless".into();
    named.preview_text = "harmless".into();
    let named = announce(&named, 0xAA, &clock);
    receive(&mut store, &named, &[], &clock);
    assert!(!granted(&store, named.1.item_id, hash));

    erase(&mut store, own.id, &clock);
    assert!(!store.blobs().has_blob(hash));
    assert_clean(dir.path());
    assert_eq!(files_under(&dir.path().join("thumbs")), [] as [&Path; 0]);

    // Once the bytes have come for that clip, they are the clip's to keep and to pass on.
    let content = [store.blobs().stage_blob(CANARY.as_bytes()).unwrap()];
    receive(&mut store, &named, &content, &clock);
    assert!(granted(&store, named.1.item_id, hash));
    erase(&mut store, named.1.item_id, &clock);
    assert!(!store.blobs().has_blob(hash));
}

#[test]
fn copying_what_a_received_clip_holds_makes_its_content_ours() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut other = open(elsewhere.path(), "other");
    let mut store = open(dir.path(), "mac");
    let body = [vec![text("words")]];
    let theirs = capture(&mut other, &body, None, &clock);
    let hash = theirs.representations[0].blob_hash;

    let honest = announce(&theirs, 1, &clock);
    receive(&mut store, &honest, &[], &clock);
    clock.advance(1_000);
    assert_eq!(
        capture(&mut store, &body, None, &clock).id,
        honest.1.item_id
    );
    assert!(granted(&store, honest.1.item_id, hash));

    // A clip that claims the digest of these words but holds something else does not swallow them.
    let mut lying = capture(&mut other, &[vec![text("swapped")]], None, &clock);
    let real = [vec![text("the words I copied")]];
    lying.content_hash = capture(&mut other, &real, None, &clock).content_hash;
    let lying = announce(&lying, 2, &clock);
    receive(&mut store, &lying, &[], &clock);
    clock.advance(1_000);
    let mine = capture(&mut store, &real, None, &clock);
    assert_ne!(mine.id, lying.1.item_id);
    assert_eq!(mine.preview_text, "the words I copied");
}

#[test]
fn content_and_clip_arrive_together_or_not_at_all() {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let clock = FakeClock::new(1_766_586_000_000);
    let mut other = open(dirs[0].path(), "mac");
    let mut store = open(dirs[1].path(), "linux");
    let formats = [vec![text(CANARY), rep("public.png", png(1))]];
    let item = capture(&mut other, &formats, None, &clock);
    let ops = other.sync_ops_since(0, 10).unwrap();
    let content: Vec<StagedFile> = item
        .representations
        .iter()
        .map(|rep| other.blobs().get_blob(rep.blob_hash).unwrap().unwrap())
        .map(|bytes| store.blobs().stage_blob(&bytes).unwrap())
        .collect();

    // One of the two files cannot be written.
    let blocked = store.blobs().blob_path(item.representations[1].blob_hash);
    write(blocked.parent().unwrap(), "in the way");
    let failed = store.apply_remote_sync_ops_batch(&ops, &content, &clock);
    assert!(matches!(failed, Err(StoreError::Io(_))), "{failed:?}");
    assert_eq!(store.get_item(item.id).unwrap(), None);
    assert_clean(dirs[1].path());

    std::fs::remove_file(blocked.parent().unwrap()).unwrap();
    let done = store.apply_remote_sync_ops_batch(&ops, &content, &clock);
    assert_eq!(done.unwrap().still_missing, []);

    // Erased meanwhile, and the same batch comes again: nothing is written back.
    erase(&mut store, item.id, &clock);
    let again = store.apply_remote_sync_ops_batch(&ops, &content, &clock);
    assert_eq!(again.unwrap().still_missing, []);
    assert_eq!(files_under(&dirs[1].path().join("blobs")), [] as [&Path; 0]);
}

/// An erase at any moment of a transfer leaves nothing, and nothing is written after it.
#[test]
fn a_transfer_that_loses_its_clip_leaves_nothing() {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let clock = FakeClock::new(1_766_586_000_000);
    let mut other = open(dirs[0].path(), "mac");
    let mut store = open(dirs[1].path(), "linux");
    for stage in 0..4 {
        clock.advance(1_000);
        let body = format!("{CANARY} {stage}");
        let item = capture(&mut other, &[vec![text(&body)]], None, &clock);
        let last = other.sync_ops_since(0, 100).unwrap().pop().unwrap();
        receive(&mut store, &last, &[], &clock);
        let part = ContentPart::Blob(item.representations[0].blob_hash);
        let erase_at = |store: &mut ShelfStore, at| {
            if stage == at {
                erase(store, item.id, &clock);
            }
        };

        erase_at(&mut store, 0);
        if stage == 0 {
            let access = store.open_partial(item.id, part).unwrap();
            assert!(matches!(access, PartialAccess::Gone));
            assert_clean(dirs[1].path());
            continue;
        }
        let mut partial = open_partial(&store, item.id, part);
        partial.append(body.as_bytes()).unwrap();
        erase_at(&mut store, 1);
        let received = partial.finish().unwrap();
        if stage == 1 {
            assert_clean(dirs[1].path());
        }
        erase_at(&mut store, 2);
        assert_eq!(store.publish(item.id, &received).unwrap(), stage == 3);
        erase_at(&mut store, 3);
        assert_clean(dirs[1].path());
        assert_eq!(
            files_under(&dirs[1].path().join("partial")),
            [] as [&Path; 0]
        );
    }
}

#[test]
fn a_copy_for_an_agent_is_made_only_while_the_clip_is_live() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let item = capture(&mut store, &[vec![text(CANARY)]], None, &clock);
    assert_eq!(store.while_kept(item.id, || 7).unwrap(), Some(7));
    store.hide_item(item.id, &clock).unwrap();
    assert_eq!(store.while_kept(item.id, || 7).unwrap(), None);
    erase(&mut store, item.id, &clock);
    assert_eq!(store.while_kept(item.id, || 7).unwrap(), None);
    // The lock was given back.
    capture(&mut store, &[vec![text("next")]], None, &clock);
}

/// Paths in a file clip lead to files on the machine it was copied on, and to nothing on any other.
#[test]
fn a_peer_cannot_pass_a_path_off_as_a_file_copied_here() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let private = dir.path().join("private");
    write(&private, "key stuff");
    let url = format!("file://{}", private.display());
    let real = capture(
        &mut store,
        &[vec![rep("public.file-url", url)]],
        None,
        &clock,
    );
    assert_eq!(store.local_file_paths(&real), [private]);

    for (id, origin) in [(1, "mac"), (2, LEGACY_ORIGIN), (3, "other")] {
        let mut op = announce(&real, id, &clock);
        if let SyncOpKind::InsertItem { item } = &mut op.1.kind {
            item.origin_device = DeviceId::new(origin);
        }
        receive(&mut store, &op, &[], &clock);
        let item = store.get_item(op.1.item_id).unwrap();
        assert_eq!(item.is_some(), origin != "mac");
        let paths = item.map(|item| store.local_file_paths(&item));
        assert!(paths.unwrap_or_default().is_empty(), "{origin}");
    }
}

#[test]
fn a_peer_cannot_keep_a_clip_on_top() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let mine = capture(&mut store, &[vec![text("mine")]], None, &clock);
    let mut pinned = mine.clone();
    pinned.updated_at_ms = u64::MAX;
    pinned.created_at_ms = u64::MAX;
    for id in 1..=3 {
        receive(&mut store, &announce(&pinned, id, &clock), &[], &clock);
    }
    assert_eq!(store.count_items(None).unwrap(), 4);

    let two_minutes = clock.advance(120_000);
    let next = capture(&mut store, &[vec![text("copied later")]], None, &clock);
    let shown = store.search(&ParsedQuery::default(), 10, 0).unwrap().items;
    assert_eq!(shown[0].id, next.id);
    assert!(shown.iter().all(|item| item.created_at_ms <= two_minutes));

    // A logical clock far in the future would win every argument, so it is not taken over.
    let mut op = announce(&mine, 4, &clock);
    op.1.hlc.wall_ms = u64::MAX;
    let refused = store.apply_remote_sync_ops_batch(&[op], &[], &clock);
    assert!(matches!(refused, Err(StoreError::ClockAhead { .. })));
    assert_eq!(store.count_items(None).unwrap(), 5);
}

#[test]
fn an_imported_clip_reaches_other_devices_once_it_is_used_or_starred() {
    let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let clock = FakeClock::new(1_766_586_000_000);
    let mut paste = open(dirs[0].path(), "paste");
    let bodies = ["left alone", "copied again", "starred"].map(|body| [vec![text(body)]]);
    let old = bodies.each_ref().map(|body| {
        clock.advance(1_000);
        capture(&mut paste, body, None, &clock)
    });
    let mut store = open(dirs[1].path(), "mac");
    store
        .insert_batch(&old, &[], DedupeMode::PreserveHistory, &clock, false)
        .unwrap();
    assert_eq!(store.latest_sync_seq().unwrap(), 0);

    clock.advance(1_000);
    assert_eq!(capture(&mut store, &bodies[1], None, &clock).id, old[1].id);
    assert!(store.set_saved(old[2].id, true, &clock).unwrap());
    assert!(store.set_saved(old[1].id, true, &clock).unwrap());
    let mut other = open(dirs[2].path(), "linux");
    let ops = store.sync_ops_since(0, 10).unwrap();
    assert_eq!(ops.len(), 3);
    other
        .apply_remote_sync_ops_batch(&ops, &[], &clock)
        .unwrap();
    let there = other.search(&ParsedQuery::default(), 10, 0).unwrap().items;
    let here = store.search(&ParsedQuery::default(), 2, 0).unwrap().items;
    assert_eq!(there, here);
    assert!(there.iter().all(|item| item.is_saved));
}
