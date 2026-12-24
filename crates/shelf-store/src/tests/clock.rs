//! Clocks that are wrong, here or on another device, and what is still true then.

use super::{capture, open, send, text};
use shelf_core::{FakeClock, ParsedQuery};
use shelf_protocol::{ClipItem, DeviceId, Hlc, ItemId, SyncOp, SyncOpKind};

use crate::ShelfStore;

const NOW: u64 = 1_766_586_000_000;
const MINUTE: u64 = 60_000;

fn copy(store: &mut ShelfStore, body: &str, clock: &FakeClock) -> ClipItem {
    capture(store, &[vec![text(body)]], None, clock)
}

fn shown(store: &ShelfStore) -> Vec<(String, bool)> {
    let page = store.search(&ParsedQuery::default(), 100, 0).unwrap();
    let line = |item: ClipItem| (item.preview_text, item.is_saved);
    page.items.into_iter().map(line).collect()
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
