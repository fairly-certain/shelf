//! The made-up history has the shape it claims, and is stored as capture would have stored it.

#![cfg(test)]

use shelf_climb::build::{DEVICE, build, kinds, open, rows};
use shelf_climb::check::Scan;
use shelf_climb::history::{CLIPS, HELD_OUT_SEED, Maker, NOW_MS, TUNING_SEED};
use shelf_climb::queries::{PAGE, cases};
use shelf_core::{FakeClock, PrivacyPolicy};
use shelf_protocol::{ClipItem, DeviceId};
use shelf_store::{IngestOptions, IngestOutcome, ingest_clipboard_items};

#[test]
fn a_history_has_the_shape_of_the_real_one() {
    for seed in [TUNING_SEED, HELD_OUT_SEED] {
        let clips = Maker::new(seed).history(CLIPS);
        let (items, _) = rows(&clips, None).unwrap();
        let share = |n: usize| n * 1_000 / items.len();
        let of = |kind: &str| {
            let counts = kinds(&items);
            let found = counts.iter().find(|(k, _)| k.as_str() == kind);
            share(found.map_or(0, |(_, n)| *n))
        };
        assert!((710..750).contains(&of("text")), "text {}", of("text"));
        assert!((120..140).contains(&of("link")), "links {}", of("link"));
        assert!((80..100).contains(&of("image")), "images {}", of("image"));
        assert!((35..55).contains(&of("code")), "code {}", of("code"));
        assert!((3..12).contains(&of("file")), "files {}", of("file"));
        assert!((1..6).contains(&of("colour")), "colours {}", of("colour"));

        let characters: usize = items.iter().map(|i| i.search_text.chars().count()).sum();
        let average = characters / items.len();
        assert!((520..600).contains(&average), "{average} characters");
        let reused = share(
            items
                .iter()
                .filter(|i| i.updated_at_ms > i.created_at_ms)
                .count(),
        );
        assert!((100..140).contains(&reused), "{reused} in 1,000 re-used");
        let addressed = share(items.iter().filter(|i| i.source_url.is_some()).count());
        assert!(
            (400..500).contains(&addressed),
            "{addressed} with an address"
        );
        // As the clipboard had them, where the address of the page is one too.
        let of_clip = |i: &ClipItem| i.representations.len() + usize::from(i.source_url.is_some());
        let formats: usize = items.iter().map(of_clip).sum();
        assert!(
            (170..210).contains(&(formats * 100 / items.len())),
            "{formats}"
        );
    }
}

/// Pins the bytes themselves, so a history made on one machine is the one made on another.
#[test]
fn a_history_is_the_same_on_every_machine() {
    let mut sum = 0u64;
    for clip in Maker::new(TUNING_SEED).history(500) {
        for byte in clip.formats.iter().flat_map(|f| &f.bytes) {
            sum = sum.rotate_left(5) ^ u64::from(*byte);
        }
        sum ^= clip.used_ms;
    }
    assert_eq!(
        sum, 9_972_461_046_086_701_198,
        "the made-up history changed: every baseline is void"
    );
}

#[test]
fn building_stores_what_capturing_would_and_searches_agree_with_a_plain_scan() {
    let clips = Maker::new(TUNING_SEED).history(600);
    let [built, captured] = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let items = build(built.path(), &clips).unwrap();
    let built = open(built.path()).unwrap();

    let mut store = open(captured.path()).unwrap();
    for (clip, item) in clips.iter().zip(&items) {
        let clock = FakeClock::new(clip.copied_ms);
        let outcome = ingest_clipboard_items(
            &mut store,
            std::slice::from_ref(&clip.formats),
            clip.source().as_ref(),
            &PrivacyPolicy::default(),
            &DeviceId::new(DEVICE),
            &clock,
            &IngestOptions {
                mark_saved: clip.starred,
                ..Default::default()
            },
        )
        .unwrap();
        let IngestOutcome::Stored { item: captured, .. } = outcome else {
            panic!("not stored: {outcome:?}");
        };
        let mut expected = item.clone();
        expected.updated_at_ms = clip.copied_ms;
        assert_eq!(*captured, expected);
        for format in &item.representations {
            let bytes = built.content(item.id, format.blob_hash).unwrap();
            assert!(bytes.is_some());
            assert_eq!(bytes, store.content(captured.id, format.blob_hash).unwrap());
        }
        assert_eq!(built.get_item(item.id).unwrap().as_ref(), Some(item));
    }

    let scan = Scan::new(&items);
    for case in cases(Maker::new(TUNING_SEED).words(), items.len()) {
        let found = built.search(&case.query, PAGE, case.offset).unwrap();
        let found: Vec<_> = found.items.iter().map(|i| i.id).collect();
        let expected = scan.find(&case.query, case.offset, PAGE);
        assert_eq!(found, expected, "{:?} from {}", case.typed, case.offset);
    }
    assert!(clips.iter().all(|clip| clip.copied_ms < NOW_MS));
}
