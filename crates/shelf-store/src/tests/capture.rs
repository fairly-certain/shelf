//! Capture stores what was copied, says so when it cannot, and never points at a missing file.

use std::fs;
use std::sync::Barrier;

use super::{capture, files_under, open, png, rename, rep, text, try_capture, write};
use crate::{IngestOptions, IngestOutcome};
use shelf_core::{Clock, FakeClock, ParsedQuery, SystemClock};
use shelf_protocol::{ContentKind, FileEntry, ItemDetails, ItemPresence};

const PAGE: &str = "https://news.example/story";

#[test]
fn two_captures_at_the_same_moment_both_succeed() {
    let dir = tempfile::tempdir().unwrap();
    drop(open(dir.path(), "mac"));
    let start = Barrier::new(2);
    std::thread::scope(|scope| {
        for name in ["app", "watcher"] {
            let (dir, start) = (dir.path(), &start);
            scope.spawn(move || {
                let mut store = open(dir, "mac");
                start.wait();
                for i in 0..40 {
                    // No source app: the case where the old code began as a reader and lost.
                    let own = [vec![text(&format!("{name} {i}"))]];
                    capture(&mut store, &own, None, &SystemClock);
                    let both = [vec![text(&format!("same {i}")), rep("public.png", png(i))]];
                    capture(&mut store, &both, None, &SystemClock);
                }
            });
        }
    });
    let store = open(dir.path(), "mac");
    let page = store.search(&ParsedQuery::default(), 500, 0).unwrap();
    assert_eq!(page.items.len(), 120);
    for item in &page.items {
        assert_eq!(store.item_presence(item), ItemPresence::Here);
    }
}

#[test]
fn a_page_address_is_where_a_clip_came_from_and_never_what_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let from_page = || rep("org.chromium.source-url", PAGE);

    let html = rep(
        "public.html",
        "<style>p{}</style><p>Fish &amp; <b>chips</b></p><!-- > --><p>today</p>",
    );
    let rich = capture(&mut store, &[vec![html, from_page()]], None, &clock);
    assert_eq!(rich.kind, ContentKind::Text);
    assert_eq!(rich.preview_text, "Fish & chips\ntoday");

    // A picture in a format Shelf has no preview for is still not a link to its page.
    let odd = rep("public.avif", b"not decodable");
    let odd = capture(&mut store, &[vec![odd, from_page()]], None, &clock);
    assert_ne!(odd.kind, ContentKind::Link);

    let picture = rep("public.png", png(5));
    let picture = capture(&mut store, &[vec![picture, from_page()]], None, &clock);
    assert_eq!(picture.kind, ContentKind::Image);

    let link = rep("public.url", "https://copied.example/");
    let link = capture(&mut store, &[vec![link, from_page()]], None, &clock);
    assert_eq!(link.kind, ContentKind::Link);
    assert_eq!(link.preview_text, "https://copied.example/");

    for item in [rich, odd, picture, link] {
        assert_eq!(item.source_url.as_deref(), Some(PAGE));
    }
}

#[test]
fn every_format_is_kept_with_the_pasteboard_item_it_belongs_to() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let item = capture(
        &mut store,
        &[
            vec![text("one"), rep("org.chromium.web-custom-data", "blocks")],
            vec![],
            vec![text("two")],
        ],
        None,
        &clock,
    );
    let kept: Vec<(&str, u32)> = item
        .representations
        .iter()
        .map(|r| (r.uti.as_str(), r.item_index))
        .collect();
    assert_eq!(
        kept,
        [
            ("public.utf8-plain-text", 0),
            ("org.chromium.web-custom-data", 0),
            ("public.utf8-plain-text", 2),
        ]
    );
}

#[test]
fn a_copied_file_is_recorded_as_it_was_and_an_edit_makes_a_new_clip() {
    let dir = tempfile::tempdir().unwrap();
    let docs = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let path = docs.path().join("plan b.txt");
    let url = format!("file://{}", path.display()).replace(' ', "%20");
    let folder = format!("file://{}", docs.path().display());
    let mut copy = || {
        let items = [
            vec![rep("public.file-url", &url)],
            vec![rep("public.file-url", &folder)],
        ];
        clock.advance(1_000);
        capture(&mut store, &items, None, &clock)
    };
    let entry = |details: &ItemDetails| -> FileEntry {
        let ItemDetails::File(meta) = details else {
            panic!("not a file clip");
        };
        assert!(meta.entries[1].is_dir);
        assert_eq!(meta.entries[1].byte_size, None);
        meta.entries[0].clone()
    };

    write(&path, "first");
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    let first = copy();
    assert_eq!(entry(&first.details).byte_size, Some(5));
    let modified_ms = modified
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    assert_eq!(
        entry(&first.details).modified_at_ms.map(u128::from),
        Some(modified_ms)
    );
    assert_eq!(copy().id, first.id);

    write(&path, "second draft");
    let second = copy();
    assert_ne!(second.id, first.id);
    assert_eq!(entry(&second.details).byte_size, Some(12));
}

#[test]
fn a_capture_that_fails_says_so_and_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let options = IngestOptions::default();

    let silent = [vec![rep("public.png", ""), rep("public.tiff", "")]];
    let outcome = try_capture(&mut store, &silent, None, &clock, &options).unwrap();
    let utis = vec!["public.png".to_owned(), "public.tiff".to_owned()];
    assert_eq!(outcome, IngestOutcome::Unreadable { utis });

    let partly = [vec![text("words"), rep("public.png", "")]];
    let outcome = try_capture(&mut store, &partly, None, &clock, &options).unwrap();
    let IngestOutcome::Stored { unreadable, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(unreadable, ["public.png"]);

    // Thumbnails cannot be written, so the picture is not stored and its blob is taken back.
    let before = files_under(&dir.path().join("blobs"));
    let thumbs = dir.path().join("thumbs");
    rename(&thumbs, dir.path().join("moved"));
    write(&thumbs, "");
    let picture = [vec![rep("public.png", png(8))]];
    assert!(try_capture(&mut store, &picture, None, &clock, &options).is_err());
    assert_eq!(files_under(&dir.path().join("blobs")), before);
    assert_eq!(store.count_items(None).unwrap(), 1);
}

#[test]
fn copying_something_again_restores_a_file_that_went_missing() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    // Larger than INLINE_BLOB_MAX_BYTES so the representation lives on disk in blobs/.
    let big = "words ".repeat(800);
    let item = capture(&mut store, &[vec![text(&big)]], None, &clock);
    fs::remove_file(store.blobs().blob_path(item.representations[0].blob_hash)).unwrap();
    assert_eq!(
        store.item_presence(&item),
        ItemPresence::Remote {
            missing_bytes: big.len() as u64
        }
    );
    clock.advance(1_000);
    let again = capture(&mut store, &[vec![text(&big)]], None, &clock);
    assert_eq!(again.id, item.id);
    assert_eq!(again.updated_at_ms, clock.now_unix_ms());
    assert_eq!(store.item_presence(&again), ItemPresence::Here);
}

#[test]
fn deferred_thumbnail_commits_without_thumb_and_attaches_later() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let raw_png = png(42);
    let options = IngestOptions {
        defer_thumbnail: true,
        ..Default::default()
    };
    let IngestOutcome::Stored { item, .. } = try_capture(
        &mut store,
        &[vec![rep("public.png", &raw_png)]],
        None,
        &clock,
        &options,
    )
    .unwrap() else {
        panic!("expected image to be stored");
    };
    assert_eq!(item.kind, ContentKind::Image);
    assert_eq!(item.details.thumb_hash(), None);
    let ItemDetails::Image(meta) = &item.details else {
        panic!("expected image details");
    };
    assert_eq!((meta.width, meta.height), (40, 30));

    let thumb_hash = store.attach_thumbnail(item.id, &raw_png).unwrap().unwrap();
    let updated = store.get_item(item.id).unwrap().unwrap();
    assert_eq!(updated.details.thumb_hash(), Some(thumb_hash));
    assert!(store.blobs().get_thumb(thumb_hash).unwrap().is_some());
    assert!(store.has_preview(item.id, thumb_hash).unwrap());
}
