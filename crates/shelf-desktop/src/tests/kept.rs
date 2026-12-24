//! Nothing the person did is dropped because the history was busy or the clipboard hard to read.

use super::*;

/// Another program that has the history to itself until this is dropped.
#[expect(
    clippy::disallowed_methods,
    reason = "home(sqlite): plays another program with the history open"
)]
fn lock(rig: &Rig) -> rusqlite::Connection {
    let program = rusqlite::Connection::open(rig.other.store.db_path()).unwrap();
    program.execute_batch("BEGIN IMMEDIATE").unwrap();
    program
}

/// Longer than SQLite itself waits for a lock.
fn outlast_sqlite() {
    std::thread::park_timeout(Duration::from_millis(5_600));
}

#[test]
fn copies_stars_and_undos_wait_for_a_busy_history_and_keep_their_order() {
    let (other, [alpha, bravo, _]) = abc();
    let mut rig = other.open_shelf();
    rig.press(Key::Right);
    rig.key(Key::Backspace, command());
    rig.until("it is hidden", |r| !r.other.is_listed(bravo));

    let program = lock(&rig);
    for text in [&b"one"[..], b"two"] {
        rig.desk.simulate_user_copy(vec![rep(TEXT, text)], None);
        rig.hear_copy();
        rig.settle();
    }
    rig.command('z');
    rig.press(Key::Right);
    assert_eq!(rig.selected(), Some(alpha));
    rig.command('s');
    outlast_sqlite();
    rig.settle();
    drop(program);
    rig.pass(60_000);
    rig.until("both copies are kept", |r| {
        r.other.store.count_items(None).unwrap() == 5
    });
    rig.settle();
    let kept = rig
        .other
        .store
        .search(&shelf_core::ParsedQuery::default(), 2, 0);
    let kept: Vec<_> = kept
        .unwrap()
        .items
        .into_iter()
        .map(|i| i.preview_text)
        .collect();
    assert_eq!(kept, ["two", "one"]);
    assert!(rig.other.item(alpha).is_saved, "the star was lost");
    assert!(rig.other.is_listed(bravo), "the undo was lost");
    let said = &rig.rt.state.notice;
    assert!(!matches!(said, Some(Notice::NotKept(_))), "{said:?}");
}

#[test]
fn a_clip_copied_from_the_shelf_becomes_the_newest_even_with_a_twin_or_from_another_device() {
    let mut other = Elsewhere::new();
    let first = other.copy_text("twin");
    let mut twin = other.item(first);
    let clock = other.clock.clone();
    clock.advance(1_000);
    twin.id = ItemId::from_unix_ms(clock.now_unix_ms(), [7; 10]);
    twin.updated_at_ms = clock.now_unix_ms();
    let twin = {
        let keep = shelf_store::DedupeMode::PreserveHistory;
        other
            .store
            .insert_item(&twin, keep, clock.as_ref())
            .unwrap()
            .0
    };
    let received = receive_file(&mut other);
    let newest = other.copy_text("newest");
    let mut rig = other.open_shelf();
    assert_eq!(rig.order(), [newest, received, twin, first]);

    for (id, steps) in [(first, 3), (received, 2)] {
        rig.press(Key::Home);
        for _ in 0..steps {
            rig.press(Key::Right);
        }
        assert_eq!(rig.selected(), Some(id));
        rig.other.clock.advance(1_000);
        rig.command('c');
        rig.settle();
        assert_eq!(rig.rt.state.notice, Some(Notice::Copied));
        let latest = rig.other.store.latest_item(None, None).unwrap().unwrap();
        assert_eq!(latest.id, id, "it was just used");
        let news = rig.other.store.sync_ops_since(0, 1_000).unwrap();
        assert_eq!(news.last().unwrap().1.item_id, id, "others hear of it");
        rig.toggle();
        rig.settle();
        rig.toggle();
        rig.settle();
        assert_eq!(rig.order()[0], id);
    }
}

/// A file clip from another device, content and all.
fn receive_file(other: &mut Elsewhere) -> ItemId {
    let mut far = Elsewhere::new();
    let id = far.copy(&[&[("public.file-url", b"file:///home/ana/notes.txt")]]);
    other.clock.advance(1_000);
    let mut item = far.item(id);
    item.origin_device = DeviceId::new("linux:0123456789abcdef");
    item.updated_at_ms = other.clock.now_unix_ms();
    let content: Vec<_> = item
        .representations
        .iter()
        .map(|rep| {
            let bytes = far.store.blobs().get_blob(rep.blob_hash).unwrap().unwrap();
            other.store.blobs().stage_blob(&bytes).unwrap()
        })
        .collect();
    let op = shelf_protocol::SyncOp {
        op_id: ItemId::from_unix_ms(1, [9; 10]),
        hlc: shelf_protocol::Hlc {
            wall_ms: item.updated_at_ms,
            counter: 0,
            device_id: item.origin_device.clone(),
        },
        item_id: id,
        kind: shelf_protocol::SyncOpKind::InsertItem {
            item: Box::new(item),
        },
    };
    let clock = other.clock.clone();
    other
        .store
        .apply_remote_sync_ops_batch(&[(1, op)], &content, clock.as_ref())
        .unwrap();
    let part = shelf_store::ContentPart::File(0);
    let shelf_store::PartialAccess::Open(partial) = other.store.open_partial(id, part).unwrap()
    else {
        panic!("the transfer could not start")
    };
    let mut partial = partial.read().unwrap();
    partial.append(b"notes").unwrap();
    let received = partial.finish().unwrap();
    assert!(other.store.publish(id, &received).unwrap());
    id
}

/// A clipboard that cannot be read, as when the app it was copied from hangs.
struct Unreadable;

impl ClipboardBackend for Unreadable {
    fn change_count(&self) -> Result<i64, shelf_platform::PlatformError> {
        Ok(1)
    }
    fn read_snapshot(
        &self,
    ) -> Result<shelf_platform::ClipboardSnapshot, shelf_platform::PlatformError> {
        Err(shelf_platform::PlatformError::Unavailable(
            "the copied content did not arrive".to_owned(),
        ))
    }
    fn write_representations(
        &self,
        _: &[ClipboardRepresentation],
        _: bool,
    ) -> Result<i64, shelf_platform::PlatformError> {
        Ok(1)
    }
}

#[test]
fn a_copy_that_could_not_be_read_is_said() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    rig.rt.update(|s, _| {
        let worker = s.worker.take().unwrap();
        s.start_capture(Box::new(Unreadable), &worker);
        s.worker = Some(worker);
    });
    rig.hear_copy();
    rig.until("Shelf says so", |r| {
        matches!(&r.rt.state.notice, Some(Notice::NotKept(why))
            if format!("{why:?}").contains("did not arrive"))
    });
}

#[test]
fn a_star_the_history_does_not_take_is_said_and_not_shown() {
    let (other, [_, _, charlie]) = abc();
    let mut rig = other.open_shelf();
    let program = lock(&rig);
    program
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE UPDATE OF is_saved ON items
             BEGIN SELECT RAISE(ABORT, 'no stars today'); END;
             COMMIT;",
        )
        .unwrap();
    rig.command('s');
    rig.until(
        "Shelf says so",
        |r| matches!(&r.rt.state.notice, Some(Notice::NotSaved(why)) if why.contains("no stars")),
    );
    rig.settle();
    assert!(!rig.rt.state.list.card(charlie).unwrap().is_saved);
}

#[test]
fn only_so_many_copies_wait_for_a_busy_history_and_the_rest_are_said() {
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    let program = lock(&rig);
    for n in 0..34 {
        let copy = shelf_platform::ClipboardSnapshot {
            items: vec![vec![rep(TEXT, format!("copy {n}").as_bytes())]],
            ..shelf_platform::ClipboardSnapshot::default()
        };
        let worker = rig.rt.state.worker.as_ref().unwrap();
        worker.send(WorkerCommand::IngestSnapshot(copy));
    }
    outlast_sqlite();
    rig.until("Shelf says so", |r| {
        r.rt.state.notice == Some(Notice::NotKept(crate::worker::NotKept::Busy))
    });
    drop(program);
    rig.pass(5_000);
    rig.until("the others are kept", |r| {
        r.other.store.count_items(None).unwrap() == 35
    });
}
