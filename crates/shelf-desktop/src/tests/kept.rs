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
            let bytes = far.store.content(id, rep.blob_hash).unwrap().unwrap();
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

#[test]
fn an_undo_pressed_in_time_is_not_overtaken_by_the_erase() {
    let (other, [_, bravo, _]) = abc();
    let mut rig = other.open_shelf();
    rig.press(Key::Right);
    rig.key(Key::Backspace, command());
    rig.until("it is hidden", |r| !r.other.is_listed(bravo));
    rig.settle();

    // The worker waits for another program from before the undo until after the erase is due.
    rig.other.clock.advance(9_500);
    let program = lock(&rig);
    rig.command('s');
    rig.turns(25);
    rig.command('z');
    rig.turns(25);
    assert!(rig.order().contains(&bravo));
    rig.other.clock.advance(2_000);
    drop(program);
    rig.settle();
    rig.settle();
    let kept = rig.other.store.get_item(bravo).unwrap();
    assert!(kept.is_some_and(|i| i.deleted_at_ms.is_none()));
}

#[test]
#[ignore = "13 seconds of real time; the test above shows the same with a fake clock"]
fn an_undo_pressed_in_time_is_not_overtaken_by_the_erase_in_real_time() {
    let real = |ms| std::thread::park_timeout(Duration::from_millis(ms));
    let (other, [alpha, bravo, _]) = abc();
    let clock = Arc::new(shelf_core::SystemClock);
    let worker =
        ShelfWorker::spawn(other.dir.path().into(), device(), clock, other.net.clone()).unwrap();
    worker.send(WorkerCommand::DeleteItem { id: bravo });
    real(9_500);
    #[expect(
        clippy::disallowed_methods,
        reason = "home(sqlite): plays another program with the history open"
    )]
    let program = rusqlite::Connection::open(other.store.db_path()).unwrap();
    program.execute_batch("BEGIN IMMEDIATE").unwrap();
    worker.send(WorkerCommand::ToggleSaved {
        id: alpha,
        saved: true,
    });
    real(300);
    worker.send(WorkerCommand::RestoreItem { id: bravo });
    real(1_700);
    drop(program);
    real(700);
    let kept = other.store.get_item(bravo).unwrap();
    assert!(kept.is_some_and(|i| i.deleted_at_ms.is_none()));
    assert!(other.item(alpha).is_saved);
}

#[test]
fn an_undo_or_a_star_for_a_clip_that_is_gone_is_said() {
    let (other, [_, bravo, charlie]) = abc();
    let mut rig = other.open_shelf();
    let clock = rig.other.clock.clone();
    rig.press(Key::Right);
    rig.key(Key::Backspace, command());
    rig.until("it is hidden", |r| !r.other.is_listed(bravo));
    rig.settle();
    // Another device deleted it too, and that is final.
    let erased = rig.other.store.erase_item(bravo, clock.as_ref()).unwrap();
    assert_eq!(erased.erased, 1);
    rig.command('z');
    rig.settle();
    assert!(!rig.order().contains(&bravo));
    assert!(rig.rt.state.notice.is_some(), "nothing came back");

    let mut rig = abc().0.open_shelf();
    let charlie = rig.selected().unwrap_or(charlie);
    let erased = rig.other.store.erase_item(charlie, clock.as_ref()).unwrap();
    assert_eq!(erased.erased, 1);
    rig.command('s');
    rig.settle();
    assert!(!rig.order().contains(&charlie), "it is still on the strip");
    assert!(rig.rt.state.notice.is_some(), "nothing was starred");
}

fn lose_a_copy(rig: &mut Rig) {
    rig.rt.update(|s, tx| {
        let why = crate::worker::NotKept::DiskFull;
        s.on_event(WorkerEvent::NotKept(why), tx);
    });
}

fn says_the_disk_is_full(rig: &Rig) -> bool {
    rig.rt.state.notice == Some(Notice::NotKept(crate::worker::NotKept::DiskFull))
}

#[test]
fn a_lost_copy_is_said_until_there_was_time_to_read_it() {
    // With the shelf open, something else is said a moment later.
    let (other, _) = abc();
    let mut rig = other.open_shelf();
    lose_a_copy(&mut rig);
    rig.command('c');
    rig.settle();
    assert_eq!(rig.rt.state.notice, Some(Notice::Copied));
    rig.pass(6_000);
    rig.until("the loss is said again", says_the_disk_is_full);
    // Closed too soon, it is said at the next open. Read once, it is not.
    rig.toggle();
    rig.toggle();
    assert!(says_the_disk_is_full(&rig));
    rig.other.clock.advance(3_000);
    rig.toggle();
    rig.toggle();
    assert_eq!(rig.rt.state.notice, None);
}

#[test]
fn a_copy_lost_with_the_shelf_closed_is_said_whatever_happens_next() {
    let mut remote = Remote::new();
    remote.rig.command('c');
    remote.rig.settle();
    remote.answer(FetchState::Fetching {
        received_bytes: 1,
        total_bytes: 7,
    });
    remote.rig.toggle();
    remote.rig.settle();
    lose_a_copy(&mut remote.rig);
    remote.arrive();
    remote.rig.settle();
    assert_eq!(remote.rig.clipboard_text(), "charlie");
    remote.rig.toggle();
    remote.rig.settle();
    assert!(
        says_the_disk_is_full(&remote.rig),
        "{:?}",
        remote.rig.rt.state.notice
    );
}

#[test]
fn a_copy_called_off_by_a_newer_one_is_said() {
    let mut remote = Remote::new();
    remote.rig.command('c');
    remote.rig.settle();
    remote.answer(FetchState::Fetching {
        received_bytes: 1,
        total_bytes: 7,
    });
    remote
        .rig
        .desk
        .simulate_user_copy(vec![rep(TEXT, b"something else")], None);
    remote.arrive();
    remote.rig.settle();
    assert_eq!(remote.rig.clipboard_text(), "something else");
    let said = remote.rig.rt.state.notice.as_ref().map(Notice::text);
    assert!(
        said.as_ref().is_some_and(|s| s.starts_with("Not copied.")),
        "{said:?}"
    );
}

#[test]
fn a_clip_deleted_elsewhere_while_a_copy_waits_for_it_is_said() {
    let mut remote = Remote::new();
    remote.rig.command('c');
    remote.rig.settle();
    remote.answer(FetchState::Cancelled);
    let said = remote.rig.rt.state.notice.clone();
    assert!(said.is_some() && said != Some(Notice::CopiesOnArrival));
}

/// Runs `sql` as another program would.
fn meddle(rig: &Rig, sql: &str) {
    let program = lock(rig);
    program.execute_batch(sql).unwrap();
    program.execute_batch("COMMIT").unwrap();
}

#[test]
fn a_reading_that_fails_is_tried_again() {
    let (other, [_, bravo, _]) = abc();
    let mut rig = other.open_shelf();
    // Exercise the SQLite `Query` retry path when `MemIndex` is not yet ready.
    rig.rt.state.mem_index = None;
    let hide = "PRAGMA legacy_alter_table = ON; ALTER TABLE items RENAME TO away";
    let show = "PRAGMA legacy_alter_table = ON; ALTER TABLE away RENAME TO items";
    // A search, with a key waiting for its answer.
    meddle(&rig, hide);
    rig.type_text("bravo");
    rig.command('c');
    rig.settle();
    assert_eq!(rig.clipboard_text(), "");
    meddle(&rig, show);
    rig.pass(5_000);
    rig.until("it is answered", |r| r.order() == [bravo]);
    rig.until("the key found its clip", |r| r.clipboard_text() == "bravo");

    // The same search read again because something changed.
    rig.press(Key::Escape);
    rig.settle();
    meddle(&rig, hide);
    rig.announce_change();
    rig.settle();
    meddle(&rig, show);
    let newer = rig.other.copy_text("newer");
    rig.pass(5_000);
    rig.until("the strip is not frozen", |r| r.order().contains(&newer));
}

#[test]
fn quitting_waits_a_while_for_a_busy_history() {
    let (other, _) = abc();
    let mut worker = other.worker();
    let mut rig = other.start();
    let program = lock(&rig);
    let copy = shelf_platform::ClipboardSnapshot {
        items: vec![vec![rep(TEXT, b"the last copy")]],
        ..shelf_platform::ClipboardSnapshot::default()
    };
    worker.send(WorkerCommand::IngestSnapshot(copy));
    std::thread::scope(|s| {
        s.spawn(|| worker.shutdown());
        outlast_sqlite();
        outlast_sqlite();
        drop(program);
    });
    rig.settle();
    assert_eq!(rig.other.store.count_items(None).unwrap(), 4);
}

#[test]
fn what_an_agent_deleted_can_be_brought_back_for_as_long_as_it_was_told() {
    let (mut other, [alpha, bravo, charlie]) = abc();
    let clock = other.clock.clone();
    other.store.hide_item(alpha, clock.as_ref()).unwrap();
    let mut rig = other.open_shelf();
    let is_kept = |rig: &Rig, id| rig.other.store.get_item(id).unwrap().is_some();
    assert_eq!(rig.order(), [charlie, bravo]);

    rig.key(Key::Backspace, command());
    rig.until("it is hidden", |r| !r.other.is_listed(charlie));
    rig.settle();
    rig.pass(12_000);
    rig.until("the person's own is erased", |r| !is_kept(r, charlie));
    assert!(is_kept(&rig, alpha));

    // Nobody touches Shelf until then.
    let left = shelf_cli::ops::UNDO_TIME_MS - 12_000;
    rig.pass(left - 60_000);
    rig.settle();
    assert!(is_kept(&rig, alpha));
    rig.pass(60_000);
    rig.until("the agent's is erased too", |r| !is_kept(r, alpha));
}
