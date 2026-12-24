//! Clocks that are wrong, here or on another device, and what is still true then.

use super::{capture, open, send, text};
use shelf_core::{Clock, FakeClock, ParsedQuery};
use shelf_protocol::{ClipItem, DeviceId, Hlc, ItemId, SyncOp, SyncOpKind};

use crate::ShelfStore;

const NOW: u64 = 1_766_586_000_000;
const MINUTE: u64 = 60_000;
const DAY: u64 = 86_400_000;

fn copy(store: &mut ShelfStore, body: &str, clock: &FakeClock) -> ClipItem {
    capture(store, &[vec![text(body)]], None, clock)
}

fn shown(store: &ShelfStore) -> Vec<(String, bool)> {
    let page = store.search(&ParsedQuery::default(), 100, 0).unwrap();
    let line = |item: ClipItem| (item.preview_text, item.is_saved);
    page.items.into_iter().map(line).collect()
}

#[test]
fn a_clock_that_was_wrong_once_does_not_stop_sync() {
    let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let mut a = open(dirs[0].path(), "mac");
    let mut b = open(dirs[1].path(), "linux");
    let mut c = open(dirs[2].path(), "phone");
    let early = copy(&mut a, "wrong clock", &FakeClock::new(NOW + 365 * DAY));
    drop(a);

    // Put right, restarted, and used as usual.
    let clock = FakeClock::new(NOW);
    let mut a = open(dirs[0].path(), "mac");
    for body in ["one", "two", "three"] {
        clock.advance(MINUTE);
        copy(&mut a, body, &clock);
    }
    a.set_saved(early.id, true, &clock).unwrap();
    let (mut to_b, mut to_c, mut back) = (0, 0, 0);
    send(&a, &mut b, &mut to_b, &clock);
    // Every edit counts for one more than the last, whichever clock made the first.
    assert_eq!(shown(&a), shown(&b));
    assert!(shown(&b).contains(&("wrong clock".to_owned(), true)));
    assert!(b.set_saved(early.id, false, &clock).unwrap());
    send(&b, &mut a, &mut back, &clock);
    assert_eq!(shown(&a), shown(&b));
    assert!(shown(&a).contains(&("wrong clock".to_owned(), false)));

    // Only that clip remembers the wrong time.
    clock.advance(MINUTE);
    copy(&mut a, "four", &clock);
    for (_, op) in a.sync_ops_since(0, 100).unwrap() {
        assert!(
            op.item_id == early.id || op.hlc.wall_ms <= NOW + DAY,
            "{op:?}"
        );
    }
    send(&a, &mut c, &mut to_c, &clock);
    send(&b, &mut c, &mut 0, &clock);
    send(&a, &mut b, &mut to_b, &clock);
    assert_eq!(shown(&c)[0].0, "four");
    assert_eq!(shown(&b)[0].0, "four");
}

/// One clock is most of a day ahead, and a third machine runs slow.
#[test]
fn clocks_far_apart_do_not_stop_sync() {
    let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let ahead = FakeClock::new(NOW + 23 * 60 * MINUTE);
    let right = FakeClock::new(NOW);
    let slow = FakeClock::new(NOW - 2 * 60 * MINUTE);
    let mut a = open(dirs[0].path(), "mac");
    let mut b = open(dirs[1].path(), "linux");
    let mut c = open(dirs[2].path(), "phone");
    let clip = copy(&mut a, "from the fast one", &ahead);
    send(&a, &mut b, &mut 0, &right);
    b.set_saved(clip.id, true, &right).unwrap();
    copy(&mut b, "from the right one", &right);
    send(&b, &mut c, &mut 0, &slow);
    send(&a, &mut c, &mut 0, &slow);
    assert_eq!(shown(&c).len(), 2);
    assert!(shown(&c).contains(&("from the fast one".to_owned(), true)));
}

#[test]
fn a_nonsense_clock_wins_no_argument_and_blocks_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(NOW);
    let mut store = open(dir.path(), "mac");
    let clip = copy(&mut store, "mine", &clock);
    let star = |wall_ms, counter, is_saved| {
        let op = SyncOp {
            op_id: ItemId::from_unix_ms(NOW, [counter as u8; 10]),
            hlc: Hlc::new(wall_ms, counter, DeviceId::new("other")),
            item_id: clip.id,
            kind: SyncOpKind::SetSaved { is_saved },
        };
        (1, op)
    };
    store
        .apply_remote_sync_ops_batch(&[star(u64::MAX, u16::MAX, true)], &[], &clock)
        .unwrap();
    assert_eq!(shown(&store), [("mine".to_owned(), false)]);

    // The last reading that counts still leaves room for the person's own next edit.
    let last = star(1 << 48, u16::MAX, true);
    store
        .apply_remote_sync_ops_batch(std::slice::from_ref(&last), &[], &clock)
        .unwrap();
    assert_eq!(shown(&store), [("mine".to_owned(), true)]);
    store.set_saved(clip.id, false, &clock).unwrap();
    store
        .apply_remote_sync_ops_batch(&[last], &[], &clock)
        .unwrap();
    assert_eq!(shown(&store), [("mine".to_owned(), false)]);
}

#[test]
fn clocks_five_minutes_apart_give_one_order() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let (fast, slow) = (FakeClock::new(NOW + 5 * MINUTE), FakeClock::new(NOW));
    let mut a = open(dirs[0].path(), "mac");
    let mut b = open(dirs[1].path(), "linux");
    let (mut to_a, mut to_b) = (0, 0);
    copy(&mut a, "from the fast one", &fast);
    send(&a, &mut b, &mut to_b, &slow);
    for clock in [&fast, &slow] {
        clock.advance(3 * MINUTE);
    }
    copy(&mut b, "three minutes later", &slow);
    send(&b, &mut a, &mut to_a, &fast);
    assert_eq!(shown(&b)[0].0, "three minutes later");
    assert_eq!(shown(&a), shown(&b));
}

#[test]
fn what_was_just_copied_is_on_top_whatever_the_clock_said_before() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), "mac");
    let clock = FakeClock::new(NOW);
    for i in 0..20 {
        clock.advance(MINUTE);
        copy(&mut store, &format!("history {i}"), &clock);
    }
    let latest = |store: &ShelfStore| store.latest_item(None, None).unwrap().unwrap();

    // Two days ahead for two copies, then put right.
    let ahead = FakeClock::new(NOW + 2 * DAY);
    copy(&mut store, "from the future", &ahead);
    ahead.advance(MINUTE);
    copy(&mut store, "and another", &ahead);
    for body in ["from the future", "just copied"] {
        clock.advance(MINUTE);
        assert_eq!(copy(&mut store, body, &clock).id, latest(&store).id);
        assert_eq!(latest(&store).updated_at_ms, clock.now_unix_ms());
    }
    let order: Vec<String> = shown(&store).into_iter().map(|(body, _)| body).collect();
    assert_eq!(
        order[..4],
        [
            "just copied",
            "from the future",
            "and another",
            "history 19"
        ]
    );

    // A flat battery: now it is the clock that is wrong, and the history that is right.
    let before = shown(&store);
    let times = |store: &ShelfStore| -> Vec<u64> {
        let page = store.search(&ParsedQuery::default(), 100, 0).unwrap();
        page.items.iter().map(|item| item.updated_at_ms).collect()
    };
    let times_before = times(&store);
    copy(&mut store, "in 1970", &FakeClock::new(1_000));
    assert_eq!(shown(&store)[0].0, "in 1970");
    assert_eq!(shown(&store)[1..], before);
    assert_eq!(times(&store)[1..], times_before);
}
