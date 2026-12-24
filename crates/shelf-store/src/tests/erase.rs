//! After a delete, nothing of the clip is left in any file, here or on the other device.

use std::collections::BTreeSet;
use std::fs;
use std::ops::Range;
use std::path::Path;

use super::{
    capture, files_containing, files_under, open, png, rename, rep, text, try_capture, write,
};
use crate::{IngestOptions, IngestSourceApp, ShelfStore};
use shelf_core::{AgentAction, Clock, FakeClock, ParsedQuery};
use shelf_protocol::{ClipItem, ItemId, SyncOp, SyncOpKind};

const CANARY: &str = "zebrafinch-quartz-7731";

/// The planted text in the forms SQLite, JSON and the index hold it, and the picture's bytes.
fn traces(picture: &[u8], thumb: &[u8]) -> Vec<Vec<u8>> {
    vec![
        CANARY.as_bytes().to_vec(),
        b"zebrafinch".to_vec(),
        // The index stores each word without the letters it shares with the one before.
        b"ebrafinch".to_vec(),
        picture.to_vec(),
        thumb.to_vec(),
    ]
}

fn browser() -> IngestSourceApp {
    IngestSourceApp {
        bundle_id: "com.google.Chrome".into(),
        name: "Chrome".into(),
        accent_argb: None,
        icon_png: Some(png(99)),
    }
}

/// Other clips around the planted ones, so index and table pages are shared.
fn neighbours(store: &mut ShelfStore, clock: &FakeClock, ids: Range<u32>) {
    for i in ids {
        clock.advance(1_000);
        let body = format!("ordinary note {i} zealous zeal quarterly");
        capture(store, &[vec![text(&body)]], Some(&browser()), clock);
    }
}

fn plant(store: &mut ShelfStore, clock: &FakeClock, picture: &[u8]) -> (ClipItem, ClipItem) {
    clock.advance(1_000);
    let words = capture(
        store,
        &[vec![
            text(&format!("my secret is {CANARY}")),
            rep("public.html", format!("<b>{CANARY}</b>")),
            rep(
                "org.chromium.source-url",
                format!("https://bank.example/{CANARY}"),
            ),
        ]],
        Some(&browser()),
        clock,
    );
    clock.advance(1_000);
    let options = IngestOptions {
        title_override: Some(format!("photo of {CANARY}")),
        ..Default::default()
    };
    let image = match try_capture(
        store,
        &[vec![rep("public.png", picture)]],
        Some(&browser()),
        clock,
        &options,
    )
    .unwrap()
    {
        crate::IngestOutcome::Stored { item, .. } => *item,
        other => panic!("{other:?}"),
    };
    (words, image)
}

/// Sends everything after `cursor`, with its blobs and thumbnails, as the sync engine does.
fn send(
    from: &ShelfStore,
    to: &mut ShelfStore,
    cursor: &mut i64,
    clock: &dyn Clock,
) -> Vec<SyncOp> {
    let ops = from.sync_ops_since(*cursor, 10_000).unwrap();
    *cursor = ops.last().map_or(*cursor, |(seq, _)| *seq);
    let outcome = to.apply_remote_sync_ops_batch(&ops, clock).unwrap();
    for item in &outcome.applied_items {
        for rep in &item.representations {
            let bytes = from.blobs().get_blob(rep.blob_hash).unwrap().unwrap();
            to.blobs().put_blob(&bytes).unwrap();
        }
        let icon = item.source_app.as_ref().and_then(|a| a.icon_hash);
        for thumb in item.details.thumb_hash().into_iter().chain(icon) {
            let bytes = from.blobs().get_thumb(thumb).unwrap().unwrap();
            to.blobs().put_thumb_bytes(&bytes).unwrap();
        }
    }
    ops.into_iter().map(|(_, op)| op).collect()
}

fn icon_exists(store: &ShelfStore, item: &ClipItem) -> bool {
    let icon = item.source_app.as_ref().unwrap().icon_hash.unwrap();
    store.blobs().get_thumb(icon).unwrap().is_some()
}

fn assert_clean(dir: &Path, traces: &[Vec<u8>]) {
    let left = files_containing(dir, traces);
    assert!(left.is_empty(), "still readable in {left:?}");
}

#[test]
fn erased_clips_are_in_no_file_on_either_device_and_never_reach_a_third() {
    let (dir_a, dir_b, dir_c) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let clock = FakeClock::new(1_766_586_000_000);
    let mut a = open(dir_a.path(), "mac");
    let mut b = open(dir_b.path(), "linux");
    let picture = png(1);

    neighbours(&mut a, &clock, 0..60);
    let (words, image) = plant(&mut a, &clock, &picture);
    neighbours(&mut a, &clock, 60..120);
    let thumb = image.details.thumb_hash().unwrap();
    let traces = traces(&picture, &a.blobs().get_thumb(thumb).unwrap().unwrap());

    a.set_saved(words.id, true, &clock).unwrap();
    for detail in [CANARY, "type:text zebraf"] {
        a.record_agent_audit("claude", AgentAction::Search, None, Some(detail), &clock)
            .unwrap();
    }
    let mut cursor = 0;
    send(&a, &mut b, &mut cursor, &clock);
    // What sync keeps beside the store: a fetched file, and a download that was cut short.
    for dir in [dir_a.path(), dir_b.path()] {
        let fetched = dir.join("files").join(words.id.to_string());
        fs::create_dir_all(&fetched).unwrap();
        write(fetched.join("statement.txt"), CANARY);
        fs::create_dir_all(dir.join("partial")).unwrap();
        let partial = dir.join("partial").join(format!("{}.0", words.id));
        write(partial, CANARY);
        assert!(files_containing(dir, &traces).len() >= 6);
    }

    for id in [words.id, image.id] {
        assert!(a.hide_item(id, &clock).unwrap());
        assert!(a.erase_item(id, &clock).unwrap());
        assert!(!a.erase_item(id, &clock).unwrap());
        assert_eq!(a.get_item(id).unwrap(), None);
    }
    assert_clean(dir_a.path(), &traces);

    let sent = send(&a, &mut b, &mut cursor, &clock);
    assert_eq!(sent.len(), 2);
    assert_clean(dir_b.path(), &traces);

    let mut c = open(dir_c.path(), "phone");
    let everything = send(&a, &mut c, &mut 0, &clock);
    assert!(!serde_json::to_string(&everything).unwrap().contains(CANARY));
    assert_clean(dir_c.path(), &traces);

    // Every other clip is intact on all three, and so is the icon they share.
    for store in [&a, &b, &c] {
        let page = store
            .search(&ParsedQuery::parse("ordinary"), 500, 0)
            .unwrap();
        assert_eq!(page.items.len(), 120);
        assert_eq!(store.count_items(None).unwrap(), 120);
        assert!(icon_exists(store, &page.items[0]));
        for item in &page.items {
            let hash = item.representations[0].blob_hash;
            assert!(store.blobs().has_blob(hash));
        }
    }
}

#[test]
fn a_delete_that_overtakes_its_clip_keeps_it_out() {
    let (dir_a, dir_b, dir_c) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let clock = FakeClock::new(1_766_586_000_000);
    let mut a = open(dir_a.path(), "mac");
    let (words, _) = plant(&mut a, &clock, &png(1));
    let insert = a.sync_ops_since(0, 1).unwrap().remove(0);
    a.erase_item(words.id, &clock).unwrap();
    let delete = a.sync_ops_since(0, 10).unwrap().pop().unwrap();
    assert!(matches!(delete.1.kind, SyncOpKind::TombstoneItem { .. }));

    let mut b = open(dir_b.path(), "linux");
    b.apply_remote_sync_op(&delete.1, &clock).unwrap();
    b.apply_remote_sync_op(&insert.1, &clock).unwrap();
    assert_eq!(b.get_item(words.id).unwrap(), None);
    drop(b);
    assert_clean(dir_b.path(), &[CANARY.into()]);

    // Both in one batch: nothing is left to fetch files for.
    let mut c = open(dir_c.path(), "phone");
    let batch = c
        .apply_remote_sync_ops_batch(&[insert, delete], &clock)
        .unwrap();
    assert!(batch.applied_items.is_empty());
    assert_clean(dir_c.path(), &[CANARY.into()]);
}

#[test]
fn a_file_two_clips_share_goes_with_the_last_of_them() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let plain = capture(&mut store, &[vec![text(CANARY)]], None, &clock);
    let rich = capture(
        &mut store,
        &[vec![text(CANARY), rep("public.html", "<b>other</b>")]],
        None,
        &clock,
    );
    let shared = plain.representations[0].blob_hash;
    assert_eq!(rich.representations[0].blob_hash, shared);

    store.erase_item(plain.id, &clock).unwrap();
    assert!(store.blobs().has_blob(shared));
    store.erase_item(rich.id, &clock).unwrap();
    assert!(!store.blobs().has_blob(shared));
    assert_clean(dir.path(), &[CANARY.into()]);
}

#[test]
fn hiding_can_be_undone_silently_and_is_finished_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let (words, image) = plant(&mut store, &clock, &png(1));
    let sent_before = store.latest_sync_seq().unwrap();

    assert!(store.hide_item(words.id, &clock).unwrap());
    assert_eq!(store.count_items(None).unwrap(), 1);
    assert!(store.restore_item(words.id).unwrap());
    assert_eq!(store.latest_sync_seq().unwrap(), sent_before);
    // Undo puts the clip back where it was, not on top.
    let order: Vec<ItemId> = store
        .search(&ParsedQuery::default(), 10, 0)
        .unwrap()
        .items
        .iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(order, [image.id, words.id]);

    store.hide_item(words.id, &clock).unwrap();
    let hidden_at = clock.now_unix_ms();
    drop(store);
    let mut store = open(dir.path(), "mac");
    assert_eq!(
        store
            .erase_hidden_older_than(hidden_at - 1, &clock)
            .unwrap(),
        0
    );
    assert_eq!(store.erase_hidden_older_than(hidden_at, &clock).unwrap(), 1);
    assert_eq!(store.get_item(words.id).unwrap(), None);
    let last = store
        .sync_ops_since(sent_before, 10)
        .unwrap()
        .pop()
        .unwrap()
        .1;
    assert_eq!(last.item_id, words.id);
    assert!(matches!(last.kind, SyncOpKind::TombstoneItem { .. }));
}

#[test]
fn an_erase_that_could_not_remove_a_file_is_finished_later() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let item = capture(&mut store, &[vec![text(CANARY)]], None, &clock);
    let blob = store.blobs().blob_path(item.representations[0].blob_hash);
    let aside = dir.path().join("aside");
    rename(&blob, &aside);
    fs::create_dir(&blob).unwrap();

    assert!(store.erase_item(item.id, &clock).is_err());
    assert_eq!(store.get_item(item.id).unwrap(), None);

    fs::remove_dir(&blob).unwrap();
    rename(&aside, &blob);
    store.erase_hidden_older_than(0, &clock).unwrap();
    assert!(!blob.exists());
    assert_clean(dir.path(), &[CANARY.into()]);
}

/// Many clips of many sizes, starred and copied again so that SQLite moves them between pages.
/// Anything left in a page's unused space would show here.
#[test]
fn no_page_keeps_an_old_copy_of_an_erased_clip() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let body = |i: usize| {
        let word = format!("xq{i:04}vk{:07}", i * 7919);
        (word.clone(), format!("{word} ").repeat(1 + (i * 37) % 400))
    };
    let mut ids = Vec::new();
    for i in 0..300 {
        clock.advance(1_000);
        ids.push(capture(&mut store, &[vec![text(&body(i).1)]], None, &clock).id);
    }
    for i in (0..300).step_by(3) {
        clock.advance(1_000);
        store.set_saved(ids[i], true, &clock).unwrap();
        capture(
            &mut store,
            &[vec![text(&body((i * 7) % 300).1)]],
            None,
            &clock,
        );
    }
    let mut kept: BTreeSet<Vec<u8>> = (0..300).map(|i| body(i).0.into_bytes()).collect();
    for i in (0..300).filter(|i| i % 2 == 0 || i % 5 == 0) {
        store.erase_item(ids[i], &clock).unwrap();
        kept.remove(body(i).0.as_bytes());
    }
    // The index drops the letters a word shares with the one before, so look for the endings.
    let kept_endings: BTreeSet<&[u8]> = kept.iter().map(|word| &word[6..]).collect();
    for file in files_under(dir.path()) {
        let raw = fs::read(&file).unwrap();
        for ending in raw
            .windows(9)
            .filter(|w| w.starts_with(b"vk") && w[2..].iter().all(u8::is_ascii_digit))
        {
            assert!(
                kept_endings.contains(ending),
                "{} still in {file:?}",
                String::from_utf8_lossy(ending)
            );
        }
    }
    assert_eq!(store.count_items(None).unwrap() as usize, kept.len());
    let blobs = files_under(&dir.path().join("blobs")).len();
    assert_eq!(blobs, kept.len());
}
