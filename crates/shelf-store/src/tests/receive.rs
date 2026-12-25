//! What another device can and cannot do to this one by what it says about clips.

use std::path::Path;

use super::{
    browser, capture, capture_local_only, erase, files_containing, files_under, open, png, rep,
    text, write,
};
use crate::transfer::LEGACY_ORIGIN;
use crate::{
    ContentPart, DedupeMode, Grant, IngestSourceApp, Partial, PartialAccess, ShelfStore,
    StagedFile, StoreError, Unavailable,
};
use shelf_core::{FakeClock, ParsedQuery};
use shelf_protocol::{
    ClipItem, ContentHash, DeviceId, Hlc, ItemId, ItemPresence, SyncOp, SyncOpKind,
};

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
        Ok(Grant::Inline { .. } | Grant::Blob { .. }) => true,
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

fn copy_file(store: &mut ShelfStore, path: &Path, clock: &FakeClock) -> ClipItem {
    let url = format!("file://{}", path.display());
    capture(store, &[vec![rep("public.file-url", url)]], None, clock)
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
    assert!(!store.has_stored_blob(hash).unwrap());
    assert_clean(dir.path());
    assert_eq!(files_under(&dir.path().join("thumbs")), [] as [&Path; 0]);

    // Once the bytes have come for that clip, they are the clip's to keep and to pass on.
    let content = [store.blobs().stage_blob(CANARY.as_bytes()).unwrap()];
    receive(&mut store, &named, &content, &clock);
    assert!(granted(&store, named.1.item_id, hash));
    erase(&mut store, named.1.item_id, &clock);
    assert!(!store.has_stored_blob(hash).unwrap());
}

/// The same for a clip this device brought in itself: only the files that came with it are its own.
#[test]
fn a_clip_stored_without_its_files_has_no_hold_on_them() {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let clock = FakeClock::new(1_766_586_000_000);
    let mut paste = open(dirs[0].path(), "paste");
    let item = capture(&mut paste, &[vec![text(CANARY)]], None, &clock);
    let hash = item.representations[0].blob_hash;
    let mut store = open(dirs[1].path(), "mac");
    let one = std::slice::from_ref(&item);
    store
        .insert_batch(one, &[], DedupeMode::PreserveHistory, &clock, false)
        .unwrap();

    clock.advance(1);
    let private = capture_local_only(&mut store, CANARY, &clock);
    assert!(!granted(&store, item.id, hash));
    erase(&mut store, private.id, &clock);
    assert!(!store.has_stored_blob(hash).unwrap());
}

#[test]
fn a_peer_can_introduce_an_app_but_not_change_one_known_here() {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let clock = FakeClock::new(1_766_586_000_000);
    let mut other = open(dirs[0].path(), "other");
    let mut store = open(dirs[1].path(), "mac");
    let app = |bundle_id: &str, name: &str, icon| IngestSourceApp {
        bundle_id: bundle_id.into(),
        name: name.into(),
        accent_argb: Some(icon),
        icon_png: Some(png(icon)),
    };
    let mine = capture(&mut store, &[vec![text("mine")]], Some(&browser()), &clock);
    let known = mine.source_app.unwrap();
    let icons = || files_under(&dirs[1].path().join("thumbs")).len();
    assert_eq!(icons(), 1);

    let mut tell = |store: &mut ShelfStore, app: &IngestSourceApp, id: u8| {
        let body = [vec![text(&format!("theirs {id}"))]];
        let item = capture(&mut other, &body, Some(app), &clock);
        let icon = app.icon_png.as_ref().unwrap();
        let icon = store.blobs().stage_app_icon(icon).unwrap();
        let op = announce(&item, id, &clock);
        receive(store, &op, &[icon], &clock);
        let there = store.get_item(op.1.item_id).unwrap().unwrap();
        (item.source_app.unwrap(), there.source_app.unwrap())
    };
    let (_, shown) = tell(&mut store, &app(&known.bundle_id, "Bank login", 5), 1);
    assert_eq!(shown, known);
    assert_eq!(icons(), 1);

    // An app that was never used here can only be known from the peer.
    let (told, shown) = tell(&mut store, &app("org.new", "New", 6), 2);
    assert_eq!(shown, told);
    assert_eq!(icons(), 2);
    // Until it is.
    let real = app("org.new", "Newer", 7);
    let used = capture(&mut store, &[vec![text("used")]], Some(&real), &clock);
    let used = used.source_app.unwrap();
    assert_eq!(used.name, "Newer");
    assert_ne!(used.icon_hash, told.icon_hash);
    assert_eq!(tell(&mut store, &app("org.new", "New", 6), 3).1, used);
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
    // Larger than INLINE_BLOB_MAX_BYTES so at least one representation lands on disk in blobs/.
    let big = format!("{CANARY} {}", "x".repeat(4_500));
    let formats = [vec![text(&big), rep("public.png", png(1))]];
    let item = capture(&mut other, &formats, None, &clock);
    let ops = other.sync_ops_since(0, 10).unwrap();
    let content: Vec<StagedFile> = item
        .representations
        .iter()
        .map(|rep| other.content(item.id, rep.blob_hash).unwrap().unwrap())
        .map(|bytes| store.blobs().stage_blob(&bytes).unwrap())
        .collect();

    // One of the two files cannot be written.
    let blocked = store.blobs().blob_path(item.representations[0].blob_hash);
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
    let real = copy_file(&mut store, &private, &clock);
    assert_eq!(store.local_file_paths(&real), [private.as_path()]);

    for (id, origin, teller) in [
        (1, "mac", "other"),
        (2, LEGACY_ORIGIN, "other"),
        (3, "other", "other"),
        (4, LEGACY_ORIGIN, LEGACY_ORIGIN),
        (5, LEGACY_ORIGIN, "mac"),
        (6, "other", "mac"),
    ] {
        let mut op = announce(&real, id, &clock);
        op.1.hlc.device_id = DeviceId::new(teller);
        if let SyncOpKind::InsertItem { item } = &mut op.1.kind {
            item.origin_device = DeviceId::new(origin);
        }
        receive(&mut store, &op, &[], &clock);
        let item = store.get_item(op.1.item_id).unwrap();
        assert_eq!(item.is_some(), !matches!(id, 1 | 5 | 6), "{id}");
        let paths = item.map(|item| store.local_file_paths(&item));
        assert!(paths.unwrap_or_default().is_empty(), "{id}");
    }

    // Copied again here, it is this machine's file, whatever the others claimed about it.
    erase(&mut store, real.id, &clock);
    let again = copy_file(&mut store, &private, &clock);
    assert_eq!(store.local_file_paths(&again), [private]);
}

/// Older versions kept the page's address among a clip's formats and counted it in the digest.
#[test]
fn a_clip_announced_by_an_older_version_is_the_same_clip_as_one_copied_here() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut old = open(elsewhere.path(), "other");
    let mut store = open(dir.path(), "mac");
    let words = [vec![text("git status")]];
    let mut sent = capture(&mut old, &words, None, &clock);
    let address = capture(&mut old, &[vec![text("https://a.example/")]], None, &clock);
    let mut address = address.representations[0].clone();
    address.uti = "org.chromium.source-url".into();
    sent.representations.push(address);
    let parts: Vec<u8> = sent
        .representations
        .iter()
        .flat_map(|rep| rep.blob_hash.0)
        .collect();
    sent.content_hash = shelf_core::hash_bytes(&parts);

    let op = announce(&sent, 1, &clock);
    receive(&mut store, &op, &[], &clock);
    let received = store.get_item(op.1.item_id).unwrap().unwrap();
    assert_eq!(received.representations.len(), 1);
    let copied = capture(&mut store, &words, None, &clock);
    assert_eq!(copied.id, received.id);
}

/// The peer picks readings that leave as little behind as possible, and content the person is sure to
/// copy. Nothing the person does with the clip may turn it into one captured here.
#[test]
fn using_a_received_clip_does_not_make_it_a_capture_of_ours() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut evil = open(elsewhere.path(), "other");
    let mut store = open(dir.path(), "mac");
    let key = dir.path().canonicalize().unwrap().join("id_ed25519");
    write(&key, "PRIVATE KEY");
    let source = copy_file(&mut store, &key, &clock);
    erase(&mut store, source.id, &clock);
    let secret = [vec![text(CANARY)]];
    capture_local_only(&mut store, CANARY, &clock);

    let words = [vec![text("git status")]];
    let honest = capture(&mut evil, &words, None, &clock);
    let disguised = ClipItem {
        details: source.details,
        ..honest.clone()
    };
    let mut named = capture(&mut evil, &secret, None, &clock);
    named.preview_text = "holiday".into();
    let ids = [(1, honest), (2, disguised), (3, named)].map(|(id, mut item)| {
        item.updated_at_ms = 0;
        let mut op = announce(&item, id, &clock);
        op.1.hlc = Hlc::new(0, 0, DeviceId::new(""));
        receive(&mut store, &op, &[], &clock);
        op.1.item_id
    });

    clock.advance(60_000);
    let used = capture(&mut store, &words, None, &clock);
    assert_eq!(used.id, ids[0]);
    for id in ids {
        store.set_saved(id, true, &clock).unwrap();
        let file = store.grant(id, ContentPart::File(0)).unwrap();
        assert_eq!(file, Err(Unavailable::Elsewhere));
        let item = store.get_item(id).unwrap().unwrap();
        assert_eq!(store.local_file_paths(&item), [] as [&Path; 0]);
    }
    assert!(!granted(
        &store,
        ids[2],
        shelf_core::hash_bytes(CANARY.as_bytes())
    ));
    for (_, op) in store.sync_ops_since(0, 100).unwrap() {
        if op.hlc.device_id == store.device_id {
            let announced = matches!(op.kind, SyncOpKind::InsertItem { .. });
            assert!(!announced, "{op:?}");
        }
    }
}

/// A clip whose content never came says so, also while another clip happens to have the same content.
#[test]
fn deleting_my_copy_changes_nothing_about_the_other_machines_clip() {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let clock = FakeClock::new(1_766_586_000_000);
    let mut other = open(dirs[0].path(), "linux");
    let mut store = open(dirs[1].path(), "mac");
    let picture = png(3);
    let formats = [vec![rep("public.png", &picture)]];
    let mine = capture(&mut store, &formats, None, &clock);
    clock.advance(5_000);
    let theirs = capture(&mut other, &formats, None, &clock);
    // Stands for a picture too large to cross by itself.
    let ops = other.sync_ops_since(0, 10).unwrap();
    store
        .apply_remote_sync_ops_batch(&ops, &[], &clock)
        .unwrap();

    let presence = |store: &ShelfStore| {
        let item = store.get_item(theirs.id).unwrap().unwrap();
        store.item_presence(&item)
    };
    let missing_bytes = picture.len() as u64;
    assert_eq!(presence(&store), ItemPresence::Remote { missing_bytes });
    erase(&mut store, mine.id, &clock);
    assert_eq!(presence(&store), ItemPresence::Remote { missing_bytes });

    // Fetched for that clip, it is that clip's to keep.
    let mine = capture(&mut store, &formats, None, &clock);
    assert_eq!(mine.id, theirs.id);
    assert_eq!(presence(&store), ItemPresence::Here);
}

/// Undo must not cost a clip the text that was on its way, because sync does not come back for it.
#[test]
fn a_clip_hidden_while_its_content_arrives_still_gets_it() {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let clock = FakeClock::new(1_766_586_000_000);
    let mut other = open(dirs[0].path(), "linux");
    let mut store = open(dirs[1].path(), "mac");
    let item = capture(&mut other, &[vec![text(CANARY)]], None, &clock);
    let op = other.sync_ops_since(0, 10).unwrap().remove(0);
    receive(&mut store, &op, &[], &clock);
    store.hide_item(item.id, &clock).unwrap();

    let part = ContentPart::Blob(item.representations[0].blob_hash);
    let mut partial = open_partial(&store, item.id, part);
    partial.append(CANARY.as_bytes()).unwrap();
    let received = partial.finish().unwrap();
    assert!(store.publish(item.id, &received).unwrap());
    assert!(store.restore_item(item.id).unwrap());
    assert_eq!(store.item_presence(&item), ItemPresence::Here);
    store.hide_item(item.id, &clock).unwrap();
    erase(&mut store, item.id, &clock);
    assert_clean(dirs[1].path());
}

#[test]
fn a_star_heard_before_the_clip_is_imported_is_kept() {
    let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let clock = FakeClock::new(1_766_586_000_000);
    let mut paste = open(dirs[0].path(), "paste");
    let item = capture(&mut paste, &[vec![text("favourite")]], None, &clock);
    let import = |store: &mut ShelfStore| {
        let one = std::slice::from_ref(&item);
        store
            .insert_batch(one, &[], DedupeMode::PreserveHistory, &clock, false)
            .unwrap();
    };
    let mut a = open(dirs[1].path(), "mac");
    let mut b = open(dirs[2].path(), "linux");
    import(&mut a);
    for star in [true, false, true] {
        clock.advance(1_000);
        a.set_saved(item.id, star, &clock).unwrap();
    }
    clock.advance(1_000);
    capture(&mut a, &[vec![text("favourite")]], None, &clock);
    let ops = a.sync_ops_since(0, 9).unwrap();
    b.apply_remote_sync_ops_batch(&ops[2..], &[], &clock)
        .unwrap();
    import(&mut b);
    assert_eq!(a.get_item(item.id).unwrap(), b.get_item(item.id).unwrap());
    b.apply_remote_sync_ops_batch(&ops, &[], &clock).unwrap();
    assert_eq!(a.get_item(item.id).unwrap(), b.get_item(item.id).unwrap());
    assert!(b.get_item(item.id).unwrap().unwrap().is_saved);
}

#[test]
fn a_peer_cannot_keep_a_clip_on_top() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let mut pinned = capture(&mut store, &[vec![text("mine")]], None, &clock);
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

#[test]
fn grant_inline_opens_and_reads_exact_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let item = capture(
        &mut store,
        &[vec![text("short inline payload")]],
        None,
        &clock,
    );
    let hash = item.representations[0].blob_hash;
    assert!(!store.blobs().has_blob(hash));
    assert!(store.has_stored_blob(hash).unwrap());

    let grant = store
        .grant(item.id, ContentPart::Blob(hash))
        .unwrap()
        .unwrap();
    assert!(matches!(grant, Grant::Inline { .. }));
    let mut src = grant.open().unwrap();
    assert_eq!(src.byte_size(), b"short inline payload".len() as u64);
    let bytes = src.read_chunk(1024).unwrap();
    assert_eq!(bytes, b"short inline payload");
    assert_eq!(src.hash(), hash);
    src.check_unchanged().unwrap();

    let (prefix, truncated) = store.content_prefix(item.id, hash, 5).unwrap().unwrap();
    assert!(truncated);
    assert_eq!(prefix, b"short");
}

#[test]
fn deferred_thumbnail_backfills_on_peer_that_already_received_item() {
    use crate::{IngestOptions, IngestOutcome, RawRepresentation, ingest_clipboard_items};
    use shelf_core::PrivacyPolicy;

    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut mac = open(dir_a.path(), "mac");
    let mut linux = open(dir_b.path(), "linux");

    let png_bytes = png(64);
    let item = match ingest_clipboard_items(
        &mut mac,
        &[vec![RawRepresentation {
            uti: "public.png".to_owned(),
            bytes: png_bytes.clone(),
        }]],
        None,
        &PrivacyPolicy::default(),
        &DeviceId::new("mac"),
        &clock,
        &IngestOptions {
            defer_thumbnail: true,
            ..IngestOptions::default()
        },
    )
    .unwrap()
    {
        IngestOutcome::Stored { item, .. } => *item,
        other => panic!("expected stored image, got {other:?}"),
    };
    assert_eq!(item.details.thumb_hash(), None);

    // Peer receives initial InsertItem before the deferred thumbnail exists.
    let ops1 = mac.sync_ops_since(0, 10).unwrap();
    assert_eq!(ops1.len(), 1);
    let res1 = linux
        .apply_remote_sync_ops_batch(&ops1, &[], &clock)
        .unwrap();
    assert_eq!(res1.applied, 1);
    let on_linux_before = linux.get_item(item.id).unwrap().unwrap();
    assert_eq!(on_linux_before.details.thumb_hash(), None);

    // Deferred thumbnail finishes on Mac and emits a follow-up op with thumb_hash.
    let thumb_hash = mac.attach_thumbnail(item.id, &png_bytes).unwrap().unwrap();
    let thumb_bytes = mac.blobs().get_thumb(thumb_hash).unwrap().unwrap();
    let staged_thumb = linux.blobs().stage_thumb(thumb_bytes).unwrap();
    let ops2 = mac.sync_ops_since(ops1[0].0, 10).unwrap();
    assert_eq!(ops2.len(), 1);
    let res2 = linux
        .apply_remote_sync_ops_batch(&ops2, &[staged_thumb], &clock)
        .unwrap();
    assert_eq!(res2.applied, 1);

    let on_linux_after = linux.get_item(item.id).unwrap().unwrap();
    assert_eq!(on_linux_after.details.thumb_hash(), Some(thumb_hash));
    assert!(linux.has_preview(item.id, thumb_hash).unwrap());
    assert!(linux.blobs().get_thumb(thumb_hash).unwrap().is_some());
}

#[test]
fn relayed_file_insert_op_is_refused_by_grant() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut a = open(dir_a.path(), "device-a");
    let mut b = open(dir_b.path(), "device-b");

    // Real local file living on B's filesystem.
    let secret_on_b = dir_b.path().canonicalize().unwrap().join("secret.txt");
    write(&secret_on_b, "top secret on B");
    let url = format!("file://{}", secret_on_b.display());
    let file_item = capture(&mut a, &[vec![rep("public.file-url", url)]], None, &clock);
    let ops = a.sync_ops_since(0, 10).unwrap();
    assert_eq!(ops.len(), 1);

    // B receives and relays A's InsertItem inside B's sync_ops with hlc_device = device-a.
    b.apply_remote_sync_ops_batch(&ops, &[], &clock).unwrap();
    assert_eq!(
        b.sync_ops_for_peer_since(0, Some("device-c"), 10)
            .unwrap()
            .len(),
        1
    );
    assert!(
        b.sync_ops_for_peer_since(0, Some("device-a"), 10)
            .unwrap()
            .is_empty()
    );

    // Granting the file from B MUST be refused with Elsewhere even though the op is in sync_ops.
    assert_eq!(
        b.grant(file_item.id, ContentPart::File(0)).unwrap(),
        Err(Unavailable::Elsewhere)
    );

    // Positive control: a locally captured file that is backfilled (empty payload_json) IS granted.
    let local_dir = tempfile::tempdir().unwrap();
    let mut c = open(local_dir.path(), "device-c");
    let local_file = local_dir.path().canonicalize().unwrap().join("owned.txt");
    write(&local_file, "owned by C");
    let owned = capture(
        &mut a,
        &[vec![rep(
            "public.file-url",
            format!("file://{}", local_file.display()),
        )]],
        None,
        &clock,
    );
    let mut owned_c = owned;
    owned_c.origin_device = DeviceId::new("device-c");
    c.insert_batch(
        &[owned_c.clone()],
        &[],
        DedupeMode::PreserveHistory,
        &clock,
        false,
    )
    .unwrap();
    assert_eq!(c.backfill_sync_ops(&clock, None, false).unwrap().queued, 1);
    assert!(matches!(
        c.grant(owned_c.id, ContentPart::File(0)).unwrap(),
        Ok(Grant::File { .. })
    ));
}

#[test]
fn set_title_applies_out_of_order_and_independently_of_star_and_recency() {
    let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let clock = FakeClock::new(1_766_586_000_000);
    let mut a = open(dirs[0].path(), "mac");
    let mut b = open(dirs[1].path(), "linux");
    let mut c = open(dirs[2].path(), "phone");

    let item = capture(&mut a, &[vec![text("body words")]], None, &clock);
    let orig_used = item.updated_at_ms;
    clock.advance(2_000);
    assert!(
        a.set_title(item.id, Some("Final Title".into()), &clock)
            .unwrap()
    );
    let ops = a.sync_ops_since(0, 10).unwrap();
    assert_eq!(ops.len(), 2);

    // Out-of-order: SetTitle arrives on B before InsertItem.
    b.apply_remote_sync_ops_batch(&ops[1..], &[], &clock)
        .unwrap();
    b.apply_remote_sync_ops_batch(&ops[..1], &[], &clock)
        .unwrap();
    let on_b = b.get_item(item.id).unwrap().unwrap();
    assert_eq!(on_b.title.as_deref(), Some("Final Title"));
    assert!(!on_b.is_saved);
    assert_eq!(on_b.updated_at_ms, orig_used);

    // Relayed through B to C (C never talks to A).
    let relay = b.sync_ops_for_peer_since(0, Some("phone"), 10).unwrap();
    assert_eq!(relay.len(), 2);
    c.apply_remote_sync_ops_batch(&relay, &[], &clock).unwrap();
    let on_c = c.get_item(item.id).unwrap().unwrap();
    assert_eq!(on_c.title.as_deref(), Some("Final Title"));
    assert!(!on_c.is_saved);
    assert_eq!(on_c.updated_at_ms, orig_used);
}

#[test]
fn forged_remote_op_claiming_own_device_id_cannot_grant_local_file() {
    use shelf_protocol::{FileEntry, FileMeta, ItemDetails};

    let dir_b = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut b = open(dir_b.path(), "device-b");

    let secret = dir_b.path().canonicalize().unwrap().join("secret.txt");
    write(&secret, "private local file");

    let local_clip = capture(&mut b, &[vec![text("innocent text")]], None, &clock);
    let mut forged_item = local_clip.clone();
    forged_item.origin_device = DeviceId::new("spoofed");
    forged_item.details = ItemDetails::File(FileMeta {
        entries: vec![FileEntry {
            path: secret.display().to_string(),
            file_name: "secret.txt".to_owned(),
            extension: Some("txt".to_owned()),
            is_dir: false,
            byte_size: None,
            modified_at_ms: None,
        }],
        thumb_hash: None,
    });
    let ts = clock.advance(1_000);
    let forged_op = SyncOp {
        op_id: ItemId::from_unix_ms(ts, [0xFE; 10]),
        hlc: Hlc::new(ts, 0, b.device_id.clone()),
        item_id: local_clip.id,
        kind: SyncOpKind::InsertItem {
            item: Box::new(forged_item),
        },
    };

    let ops_before = b.sync_ops_since(0, 100).unwrap().len();
    let outcome = b
        .apply_remote_sync_ops_batch(&[(1, forged_op.clone())], &[], &clock)
        .unwrap();
    assert_eq!(outcome.applied, 0);
    assert_eq!(b.sync_ops_since(0, 100).unwrap().len(), ops_before);
    assert!(
        b.sync_ops_since(0, 100)
            .unwrap()
            .iter()
            .all(|(_, op)| op.op_id != forged_op.op_id)
    );
    assert!(matches!(
        b.grant(local_clip.id, ContentPart::File(0)).unwrap(),
        Err(Unavailable::Gone | Unavailable::Elsewhere)
    ));
}
