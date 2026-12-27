//! After a delete, nothing of the clip is left in any file, here or on the other device.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::ops::Range;
use std::path::Path;
use std::time::Duration;

use super::{
    browser, capture, erase, files_containing, files_under, open, png, rename, rep, send, text,
    try_capture, write,
};
use crate::erase::REWRITE_LOCK;
use crate::schema::BUSY_WAIT;
use crate::{DedupeMode, EraseReport, IngestOptions, ShelfStore, Unfinished};
use shelf_core::{AgentAction, Clock, FakeClock, ParsedQuery, SystemClock};
use shelf_protocol::{ClipItem, DeviceId, ItemId, SyncOpKind};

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
                format!("https://{CANARY}.example/{CANARY}"),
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
    let detail = Some(CANARY);
    a.record_agent_audit("claude", AgentAction::Get, Some(words.id), detail, &clock)
        .unwrap();
    let mut cursor = 0;
    send(&a, &mut b, &mut cursor, &clock);
    let wait = crate::Wait {
        until_ms: 9,
        is_private: false,
    };
    for store in [&mut a, &mut b] {
        store
            .save_site_icon(&format!("{CANARY}.example"), Err(wait))
            .unwrap();
    }
    // Copies kept beside the store: a fetched file, a download cut short, and an agent's export.
    for dir in [dir_a.path(), dir_b.path()] {
        let fetched = dir.join("files").join(words.id.to_string());
        fs::create_dir_all(&fetched).unwrap();
        write(fetched.join("statement.txt"), CANARY);
        fs::create_dir_all(dir.join("partial")).unwrap();
        let partial = dir.join("partial").join(format!("{}.0", words.id));
        write(partial, CANARY);
        fs::create_dir_all(dir.join("exports")).unwrap();
        for name in [
            format!("{}.txt", words.id),
            format!("{}-0a1b2c3d.txt", words.id),
        ] {
            write(dir.join("exports").join(name), CANARY);
        }
        assert!(files_containing(dir, &traces).len() >= 6);
    }

    for id in [words.id, image.id] {
        assert!(a.hide_item(id, &clock).unwrap());
        erase(&mut a, id, &clock);
        assert_eq!(a.erase_item(id, &clock).unwrap().erased, 0);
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
            assert!(store.has_stored_blob(hash).unwrap());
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
    erase(&mut a, words.id, &clock);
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
        .apply_remote_sync_ops_batch(&[insert, delete], &[], &clock)
        .unwrap();
    assert!(batch.still_missing.is_empty());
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
    let rich_plain = rich
        .representations
        .iter()
        .find(|r| r.uti == "public.utf8-plain-text")
        .unwrap()
        .blob_hash;
    assert_eq!(rich_plain, shared);

    erase(&mut store, plain.id, &clock);
    assert!(store.has_stored_blob(shared).unwrap());
    erase(&mut store, rich.id, &clock);
    assert!(!store.has_stored_blob(shared).unwrap());
    assert_clean(dir.path(), &[CANARY.into()]);
}

#[test]
fn hiding_can_be_undone_unnoticed_and_is_finished_after_a_restart() {
    let (dir, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let mut other = open(dir_b.path(), "linux");
    let (words, image) = plant(&mut store, &clock, &png(1));
    send(&store, &mut other, &mut 0, &clock);
    let there = other.search(&ParsedQuery::default(), 10, 0).unwrap();

    assert!(store.hide_item(words.id, &clock).unwrap());
    assert_eq!(store.count_items(None).unwrap(), 1);
    assert!(store.restore_item(words.id).unwrap());
    // The other device hears of the clip once more and has nothing to do.
    let ops = store.sync_ops_since(0, 10).unwrap();
    assert_eq!(ops.len(), 2);
    let again = other
        .apply_remote_sync_ops_batch(&ops, &[], &clock)
        .unwrap();
    assert_eq!((again.applied, again.still_missing.len()), (0, 0));
    assert_eq!(other.search(&ParsedQuery::default(), 10, 0).unwrap(), there);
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
    let mut erased_until = |ms| store.erase_hidden_older_than(ms, &clock).unwrap().erased;
    assert_eq!(erased_until(hidden_at - 1), 0);
    assert_eq!(erased_until(hidden_at), 1);
    assert_eq!(store.get_item(words.id).unwrap(), None);
    let last = store.sync_ops_since(0, 10).unwrap().pop().unwrap().1;
    assert_eq!(last.item_id, words.id);
    assert!(matches!(last.kind, SyncOpKind::TombstoneItem { .. }));
}

fn queue(store: &ShelfStore) -> Vec<(String, String)> {
    store
        .conn
        .prepare("SELECT kind, target FROM pending_erase")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn an_erase_says_when_a_file_stays_and_removes_the_rest_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let body = format!("{CANARY} {}", "padding words ".repeat(350));
    let blob = store
        .blobs()
        .blob_path(shelf_core::hash_bytes(body.as_bytes()));
    let outside = tempfile::tempdir().unwrap();
    let item = capture(&mut store, &[vec![text(&body)]], None, &clock);
    rename(&blob, outside.path().join("aside"));
    fs::create_dir(&blob).unwrap();

    let report = store.erase_item(item.id, &clock).unwrap();
    assert!(matches!(report.unfinished, Some(Unfinished::Failed(_))));
    // The text is gone from the database and its log all the same.
    assert_clean(dir.path(), &[CANARY.into()]);
    let hash = item.representations[0].blob_hash.to_hex();
    assert_eq!(queue(&store), [("blob".to_owned(), hash)]);

    fs::remove_dir(&blob).unwrap();
    rename(outside.path().join("aside"), &blob);
    let done = store.erase_hidden_older_than(0, &clock).unwrap();
    assert_eq!(done, EraseReport::default());
    assert!(!blob.exists());
}

#[test]
fn an_erase_says_when_someone_is_still_reading_and_finishes_later() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let reader = open(dir.path(), "mac");
    // As patient as a connection opened during the upgrade. Writers must not wait for that.
    let patience = Duration::from_secs(20);
    store.conn.busy_timeout(patience).unwrap();
    capture(&mut store, &[vec![text("something to read")]], None, &clock);
    let item = capture(&mut store, &[vec![text(CANARY)]], None, &clock);
    reader.conn.execute_batch("BEGIN").unwrap();
    assert_eq!(reader.count_items(None).unwrap(), 2);

    let started = SystemClock.now_unix_ms();
    let report = store.erase_item(item.id, &clock).unwrap();
    assert!(SystemClock.now_unix_ms() - started < 10_000);
    assert_eq!(report.erased, 1);
    assert_eq!(report.unfinished, Some(Unfinished::InUse));
    assert_eq!(store.get_item(item.id).unwrap(), None);
    let again = store.erase_hidden_older_than(0, &clock).unwrap();
    assert_eq!(again.unfinished, Some(Unfinished::InUse));

    reader.conn.execute_batch("COMMIT").unwrap();
    let done = store.erase_hidden_older_than(0, &clock).unwrap();
    assert_eq!(done, EraseReport::default());
    assert_eq!(queue(&store), []);
    assert_clean(dir.path(), &[CANARY.into()]);
}

#[test]
fn the_log_is_emptied_even_when_the_file_cannot_be_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let item = capture(&mut store, &[vec![text(CANARY)]], None, &clock);
    store
        .conn
        .execute("INSERT INTO pending_erase VALUES ('vacuum', '')", [])
        .unwrap();
    // `VACUUM` attaches a database of its own, and SQLite allows ten.
    for i in 0..10 {
        let attach = format!("ATTACH ':memory:' AS extra{i}");
        store.conn.execute_batch(&attach).unwrap();
    }
    let report = store.erase_item(item.id, &clock).unwrap();
    assert!(matches!(report.unfinished, Some(Unfinished::Failed(_))));
    assert_clean(dir.path(), &[CANARY.into()]);
    assert_eq!(queue(&store), [("vacuum".to_owned(), String::new())]);
    for i in 0..10 {
        let detach = format!("DETACH extra{i}");
        store.conn.execute_batch(&detach).unwrap();
    }
    let done = store.erase_hidden_older_than(0, &clock).unwrap();
    assert_eq!(done, EraseReport::default());
}

/// The rewrite takes seconds on a large history, so a reader must not make it happen again.
#[test]
fn a_rewrite_that_worked_is_not_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    capture(&mut store, &[vec![text("something to read")]], None, &clock);
    store
        .conn
        .execute("INSERT INTO pending_erase VALUES ('vacuum', '')", [])
        .unwrap();
    let reader = open(dir.path(), "mac");
    reader.conn.execute_batch("BEGIN").unwrap();
    assert_eq!(reader.count_items(None).unwrap(), 1);

    let report = store.erase_hidden_older_than(0, &clock).unwrap();
    assert_eq!(report.unfinished, Some(Unfinished::InUse));
    // Only the log is left to do.
    assert_eq!(queue(&store), [("pages".to_owned(), String::new())]);
    reader.conn.execute_batch("COMMIT").unwrap();
    let done = store.erase_hidden_older_than(0, &clock).unwrap();
    assert_eq!(done, EraseReport::default());
    assert_eq!(queue(&store), []);
}

/// The app and the CLI often start together, and both find the rewrite waiting.
#[test]
fn only_one_of_two_processes_rewrites_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    capture(&mut store, &[vec![text("something to keep")]], None, &clock);
    // Every rewrite raises this number by one.
    let rewrites = |store: &ShelfStore| -> i64 {
        let sql = "PRAGMA schema_version";
        store.conn.query_row(sql, [], |r| r.get(0)).unwrap()
    };
    let before = rewrites(&store);
    let queued = "INSERT INTO pending_erase VALUES ('vacuum', '')";
    store.conn.execute(queued, []).unwrap();
    // While another is at it, this one leaves it alone and says that it is not done.
    write(dir.path().join(REWRITE_LOCK), "");
    let other = File::open(dir.path().join(REWRITE_LOCK)).unwrap();
    other.try_lock().unwrap();
    // The running app holds this one all day, and it is no reason to wait.
    let app = File::open(dir.path()).unwrap();
    app.try_lock().unwrap();
    let waiting = store.erase_hidden_older_than(0, &clock).unwrap();
    assert_eq!(waiting.unfinished, Some(Unfinished::InUse));
    assert_eq!(rewrites(&store), before);
    drop(other);

    // Another that finished just before this one got its turn has left nothing to do.
    let mut process = open(dir.path(), "mac");
    let done = process.erase_hidden_older_than(0, &clock).unwrap();
    assert_eq!(done, EraseReport::default());
    assert_eq!(rewrites(&store), before + 1);
    assert_eq!(store.rewrite_file().unwrap(), []);
    assert_eq!(rewrites(&store), before + 1);
    assert_eq!(queue(&store), []);
}

/// The trigger stands in for another process that erases a clip while the file is being rewritten.
/// The index was built with that clip's words in it, so it has to be built again.
#[test]
fn a_rewrite_does_not_answer_for_a_clip_erased_during_it() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    capture(&mut store, &[vec![text("something to keep")]], None, &clock);
    store
        .conn
        .execute_batch(
            "INSERT INTO pending_erase VALUES ('vacuum', 'one clip');
             CREATE TEMP TRIGGER other AFTER INSERT ON items_fts_idx BEGIN
                 INSERT OR IGNORE INTO pending_erase VALUES ('vacuum', 'another clip');
             END",
        )
        .unwrap();
    drop(store.erase_hidden_older_than(0, &clock).unwrap());
    let other = ("vacuum".to_owned(), "another clip".to_owned());
    assert_eq!(queue(&store), [other]);
    store.conn.execute("DROP TRIGGER other", []).unwrap();
    let done = store.erase_hidden_older_than(0, &clock).unwrap();
    assert_eq!(done, EraseReport::default());
    assert_eq!(queue(&store), []);
}

/// FTS5 notes which word each page of its index starts with, and forgets to erase that.
#[test]
fn no_word_of_an_erased_clip_stays_in_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let word = |i: u64| shelf_core::hash_bytes(&i.to_be_bytes()).to_hex()[..16].to_owned();
    let mut clips = Vec::new();
    for i in 0..3_000 {
        let body = format!("the note {}", word(i));
        let cls = shelf_core::classify_text(&body);
        clips.push(ClipItem {
            id: ItemId::from_unix_ms(1_760_000_000_000 + i, [3; 10]),
            created_at_ms: 1_760_000_000_000 + i,
            updated_at_ms: 1_760_000_000_000 + i,
            origin_device: DeviceId::new("mac"),
            kind: cls.kind,
            details: cls.details,
            title: cls.title,
            preview_text: cls.preview_text,
            search_text: cls.search_text,
            content_hash: shelf_core::hash_bytes(body.as_bytes()),
            source_app: None,
            source_url: None,
            representations: Vec::new(),
            is_saved: false,
            is_local_only: false,
            deleted_at_ms: None,
        });
    }
    let mode = DedupeMode::PreserveHistory;
    for some in clips.chunks(100) {
        store.insert_batch(some, &[], mode, &clock, false).unwrap();
    }
    // The small steps in which FTS5 tidies up after enough copies. Each notes a whole word.
    let merge = "INSERT INTO items_fts(items_fts, rank) VALUES ('merge', ?1)";
    store.conn.execute(merge, [-1]).unwrap();
    for _ in 0..20 {
        store.conn.execute(merge, [1]).unwrap();
    }
    let noted = |store: &ShelfStore| -> Vec<String> {
        let sql = "SELECT substr(CAST(term AS TEXT), 2) FROM items_fts_idx";
        let mut read = store.conn.prepare(sql).unwrap();
        let rows = read.query_map([], |r| r.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    };
    let terms = noted(&store);
    let whole = (0..3_000).find(|i| terms.contains(&word(*i))).unwrap();
    // Enough of them are alone in how they start.
    let part = (0..3_000)
        .find(|i| *i != whole && terms.contains(&word(*i)[..4].to_owned()))
        .unwrap();

    for i in [whole, part] {
        erase(&mut store, clips[i as usize].id, &clock);
        for term in noted(&store) {
            let is_lost = !term.is_empty() && word(i).starts_with(&term);
            let has_clip = |other| other != i && other != whole && word(other).starts_with(&term);
            assert!(!is_lost || (0..3_000).any(has_clip), "{term}");
        }
        assert_clean(dir.path(), &[word(i).into_bytes()]);
        assert_eq!(queue(&store), []);
    }
    let found = store.search(&ParsedQuery::parse("note"), 5_000, 0).unwrap();
    assert_eq!(found.items.len(), 2_998);
}

fn too_big_to_write_at_once() -> Vec<u8> {
    let mut noise = vec![0; 60 * 1024 * 1024];
    blake3::Hasher::new().finalize_xof().fill(&mut noise);
    [CANARY.as_bytes(), &noise].concat()
}

const DOOMED_DIR: &str = "SHELF_TEST_DOOMED_DIR";

/// Does nothing by itself: the next test runs it in a process of its own and kills that.
#[test]
fn doomed_capture() {
    if let Ok(dir) = std::env::var(DOOMED_DIR) {
        let mut store = open(Path::new(&dir), "mac");
        let formats = [vec![rep("public.data", too_big_to_write_at_once())]];
        capture(&mut store, &formats, None, &FakeClock::new(1));
    }
}

#[test]
#[expect(clippy::disallowed_methods, reason = "a real process to kill")]
fn a_capture_killed_half_way_leaves_nothing_an_erase_misses() {
    let clock = FakeClock::new(1_766_586_000_000);
    for restarted in [false, true] {
        // On a busy machine the OS can occasionally preempt this test thread long enough for the
        // child to finish `COMMIT` before `SIGKILL` arrives; retry until we truly killed it mid-way.
        let mut killed_midway = false;
        for _attempt in 0..5 {
            let dir = tempfile::tempdir().unwrap();
            let mut store = open(dir.path(), "mac");
            let unfinished = dir.path().join("unfinished");
            let mut doomed = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tests::erase::doomed_capture"])
                .env(DOOMED_DIR, dir.path())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let half_written = || {
                fs::read_dir(&unfinished)
                    .into_iter()
                    .flatten()
                    .any(|entry| {
                        entry
                            .ok()
                            .and_then(|e| e.metadata().ok())
                            .is_some_and(|meta| meta.len() > 64 * 1024)
                    })
            };
            let mut finished_first = false;
            while !half_written() {
                if doomed.try_wait().unwrap().is_some() {
                    finished_first = true;
                    break;
                }
            }
            if finished_first {
                continue;
            }
            doomed.kill().unwrap();
            doomed.wait().unwrap();
            let committed_rows: i64 = store
                .conn
                .query_row("SELECT count(*) FROM items", [], |r| r.get(0))
                .unwrap();
            if committed_rows > 0 {
                continue;
            }
            killed_midway = true;
            assert_eq!(files_containing(dir.path(), &[CANARY.into()]).len(), 1);

            if restarted {
                // It was never a clip, so nobody can ask for it to be erased.
                drop(open(dir.path(), "mac"));
            } else {
                let formats = [vec![rep("public.data", too_big_to_write_at_once())]];
                let item = capture(&mut store, &formats, None, &clock);
                erase(&mut store, item.id, &clock);
            }
            assert_clean(dir.path(), &[CANARY.into()]);
            break;
        }
        assert!(
            killed_midway,
            "child committed before kill on every attempt (restarted={restarted})"
        );
    }
}

#[test]
fn a_capture_killed_between_rename_and_commit_is_reaped_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let store = open(dir.path(), "mac");

    // 1. Orphaned blob in `blobs/` with a `.ref` marker in `unfinished/` and no committed row.
    let payload = [CANARY.as_bytes(), &vec![b'x'; 8 * 1024]].concat();
    let staged = store.blobs().stage_blob(&payload).unwrap();
    assert!(!staged.is_inline());
    let orphan_path = store.blobs().blob_path(staged.hash());
    fs::create_dir_all(orphan_path.parent().unwrap()).unwrap();
    write(&orphan_path, staged.stored_bytes());
    let marker = dir.path().join("unfinished").join(".landing.99999.0.ref");
    write(
        &marker,
        format!("blob {}\n", staged.hash().to_hex()).as_bytes(),
    );
    drop(store);

    let mut reopened = open(dir.path(), "mac");
    assert_clean(dir.path(), &[CANARY.into()]);
    assert!(!marker.exists());

    // 2. A committed clip whose `.ref` marker remained after `COMMIT` must stay intact on reopen.
    let committed_payload = [b"keep-me-".as_slice(), &vec![b'y'; 8 * 1024]].concat();
    let item = capture(
        &mut reopened,
        &[vec![rep("public.data", committed_payload.clone())]],
        None,
        &clock,
    );
    let kept_hash = item.representations[0].blob_hash;
    write(&marker, format!("blob {}\n", kept_hash.to_hex()).as_bytes());
    drop(reopened);

    let verified = open(dir.path(), "mac");
    assert!(!marker.exists());
    assert_eq!(
        verified.content(item.id, kept_hash).unwrap().unwrap(),
        committed_payload
    );
}

/// The trigger stands in for another process whose erase commits while this one is emptying the
/// log. That process may be killed before it can clean up, so its request must stay queued.
#[test]
fn finishing_one_erase_does_not_forget_another() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let mut store = open(dir.path(), "mac");
    let item = capture(&mut store, &[vec![text(CANARY)]], None, &clock);
    store
        .conn
        .execute_batch(
            "CREATE TEMP TRIGGER other AFTER DELETE ON pending_erase WHEN old.kind = 'files' BEGIN
                 INSERT INTO pending_erase VALUES ('pages', 'another clip');
             END",
        )
        .unwrap();
    erase(&mut store, item.id, &clock);
    let other = ("pages".to_owned(), "another clip".to_owned());
    assert_eq!(queue(&store), [other]);
}

/// The rewrite after an upgrade holds the write lock for longer than a write normally waits.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test outlasts the ordinary busy timeout"
)]
fn nothing_fails_while_the_file_is_rewritten() {
    const TEST_BUSY_WAIT: Duration = Duration::from_millis(200);
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_586_000_000);
    let rewriting = open(dir.path(), "mac");
    rewriting
        .conn
        .execute_batch("INSERT INTO pending_erase VALUES ('vacuum', ''); BEGIN IMMEDIATE")
        .unwrap();
    std::thread::scope(|scope| {
        let capture = scope.spawn(|| {
            let mut store = open(dir.path(), "mac");
            store.set_busy_wait_for_test(TEST_BUSY_WAIT).unwrap();
            capture(&mut store, &[vec![text("copied meanwhile")]], None, &clock);
            let restored: u64 = store
                .conn
                .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
                .unwrap();
            assert_eq!(u128::from(restored), TEST_BUSY_WAIT.as_millis());
        });
        std::thread::sleep(TEST_BUSY_WAIT + Duration::from_millis(250));
        assert!(!capture.is_finished());
        rewriting.conn.execute_batch("COMMIT").unwrap();
    });
    // That patience was for the rewrite. A connection opened meanwhile must keep the default wait.
    let store = open(dir.path(), "mac");
    let wait: u64 = store
        .conn
        .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
        .unwrap();
    assert_eq!(u128::from(wait), BUSY_WAIT.as_millis());
    assert_eq!(rewriting.count_items(None).unwrap(), 1);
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
        erase(&mut store, ids[i], &clock);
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
    let disk_blobs = files_under(&dir.path().join("blobs")).len();
    let inline_blobs: i64 = store
        .conn
        .query_row("SELECT count(*) FROM inline_blobs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(disk_blobs + inline_blobs as usize, kept.len());
}
